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
        "The shared task no longer matches the last confirmed server record. Reopen its history from the beginning.",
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
    if local_retired(&tx, &context.channel_id, &context.agent_id, &task)?.is_some() {
        return Err(retired_error());
    }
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
            "SELECT observed_generation, last_order, last_event_id, archived FROM shared_task_cursors
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
            params![context.channel_id, context.agent_id, task],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()
        .map_err(journal_error)?;
    let (generation, order, source_event, archived) = cursor.ok_or_else(defer)?;
    if generation != context.generation {
        return Err(stale());
    }
    if archived {
        return Err(ErrorBody::new(
            "task_archived",
            false,
            "This shared task is archived. Restore it before saving an update.",
        ));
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
    expected_task: Option<&str>,
    after: i64,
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
    let newer: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM shared_task_cursors
         WHERE channel_id = ?1 AND agent_id = ?2 AND observed_generation > ?3)",
            params![channel, agent, generation],
            |row| row.get(0),
        )
        .map_err(journal_error)?;
    if newer {
        return Err(regression());
    }
    let requested_task = page["task_id"].as_str().map(task_memory::id).transpose()?;
    if requested_task.as_deref() != expected_task {
        return Err(bad_remote());
    }
    let through = page["next_after"].as_i64().ok_or_else(bad_remote)?;
    let complete = !page["has_more"].as_bool().ok_or_else(bad_remote)?;
    if through < after || (through == after && !complete) {
        return Err(bad_remote());
    }
    if let Some(task) = &requested_task
        && retired_on_device(&tx, channel, task)?
    {
        return Err(retired_error());
    }
    // A successful page confirms the current history boundary even when it
    // contains no events. The queued writes keep their original replay anchor.
    tx.execute(
        "DELETE FROM shared_task_cursors WHERE channel_id = ?1 AND agent_id = ?2
         AND (visibility_floor <> ?3 OR observed_generation <> ?4)",
        params![channel, agent, floor, generation],
    )
    .map_err(journal_error)?;
    // A recent server reports the head of the visible feed from the same
    // snapshot as this page. Older servers can still serve their usual pages.
    if let (Some(task), Some(head)) = (&requested_task, page.get("visible_head")) {
        let order = head["order"]
            .as_i64()
            .filter(|order| *order > 0)
            .ok_or_else(bad_remote)?;
        let event = head["event_id"]
            .as_str()
            .ok_or_else(bad_remote)
            .and_then(task_memory::id)?;
        if through > after.max(order) || (complete && after <= order && through != order) {
            return Err(bad_remote());
        }
        let removed = tx
            .execute(
                "DELETE FROM shared_task_cursors
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3
               AND (last_order > ?4 OR (last_order = ?4 AND last_event_id <> ?5))",
                params![channel, agent, task, order, event],
            )
            .map_err(journal_error)?;
        if removed != 0 {
            // Queued edits keep their original anchor so replay can verify it.
            tx.commit().map_err(journal_error)?;
            return Err(regression());
        }
    }
    let mut cursors: HashMap<String, (i64, String)> = HashMap::new();
    let mut previous_order = after;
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
        if requested_task
            .as_ref()
            .is_some_and(|expected| *expected != task)
        {
            return Err(bad_remote());
        }
        if retired_on_device(&tx, channel, &task)? {
            continue;
        }
        let id = event["record"]["source_event_id"]
            .as_str()
            .ok_or_else(bad_remote)
            .and_then(task_memory::id)?;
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
    if previous_order != through {
        return Err(bad_remote());
    }
    for (task, (last, event)) in cursors {
        tx.execute(
            "UPDATE shared_task_cursors SET last_order = ?4, last_event_id = ?5, last_confirmed_at = ?6
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3 AND last_order <= ?4",
            params![channel, agent, task, last, event, confirmed],
        ).map_err(journal_error)?;
    }
    if let Some(task) = requested_task {
        tx.execute(
            "UPDATE shared_task_cursors SET brief_json = ?4, last_confirmed_at = ?5, archived = ?6,
                 coverage_complete = CASE
                     WHEN (?7 = 0 OR ?7 <= coverage_through)
                          AND ?8 >= COALESCE(coverage_through, 0) THEN ?9
                     ELSE coverage_complete END,
                 coverage_through = CASE WHEN ?7 = 0 OR ?7 <= coverage_through
                     THEN MAX(COALESCE(coverage_through, 0), ?8)
                     ELSE coverage_through END
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
            params![
                channel,
                agent,
                task,
                page["brief"].to_string(),
                confirmed,
                page["archived"] == true,
                after,
                through,
                complete,
            ],
        )
        .map_err(journal_error)?;
    }
    tx.commit().map_err(journal_error)
}

pub struct Pending {
    pub sequence: i64,
    pub channel: String,
    pub agent: String,
    pub binding: String,
    pub task: String,
    pub operation: String,
    pub generation: i64,
    pub request: Value,
}

pub fn pending(db: &Connection, now: i64, after: i64) -> Result<Vec<Pending>, ErrorBody> {
    let mut stmt = db.prepare(
        "SELECT q.channel_id, q.agent_id, q.binding_id, q.task_id, q.operation_id, q.generation, q.request_json, q.sequence
         FROM shared_task_outbox q
         WHERE q.sequence > ?2 AND q.state IN ('pending', 'uncertain') AND q.retry_after <= ?1
           AND NOT EXISTS (
              SELECT 1 FROM shared_task_outbox earlier
              WHERE earlier.channel_id = q.channel_id AND earlier.agent_id = q.agent_id
                AND earlier.task_id = q.task_id AND earlier.sequence < q.sequence
                AND earlier.state IN ('pending', 'uncertain')
           )
         ORDER BY q.sequence LIMIT 32",
    ).map_err(journal_error)?;
    let rows = stmt
        .query_map(params![now, after], |row| {
            let request: String = row.get(6)?;
            let request = serde_json::from_str(&request).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            Ok(Pending {
                sequence: row.get(7)?,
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

pub fn record_restore_epoch(
    db: &Connection,
    operation: &str,
    response: &Value,
) -> Result<(), ErrorBody> {
    let epoch = response["restore_epoch"]
        .as_str()
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .ok_or_else(bad_remote)?
        .to_string();
    let updated = db.execute(
        "UPDATE shared_task_outbox SET request_json = json_set(request_json, '$.restore_epoch', ?2)
         WHERE operation_id = ?1 AND state IN ('pending', 'uncertain')
           AND (json_extract(request_json, '$.restore_epoch') IS NULL
                OR json_extract(request_json, '$.restore_epoch') = ?2)",
        params![operation, epoch],
    ).map_err(journal_error)?;
    if updated == 1 {
        Ok(())
    } else {
        Err(regression())
    }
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

/// Settle pending intents under the same sign-in barrier as ordinary drafts.
pub(crate) fn hold_profile(
    tx: &rusqlite::Transaction<'_>,
    profile: &str,
    reason: &str,
) -> Result<(), ErrorBody> {
    tx.execute(
        "UPDATE task_publications SET state = 'held', reason = ?2
         WHERE profile_id = ?1 AND state = 'pending'",
        params![profile, reason],
    )
    .map_err(journal_error)?;
    tx.execute(
        "UPDATE shared_task_outbox SET state = 'held', reason = ?2
         WHERE channel_id IN (SELECT channel_id FROM channels WHERE profile_id = ?1)
           AND state IN ('pending', 'uncertain')",
        params![profile, reason],
    )
    .map_err(journal_error)?;
    Ok(())
}

/// Preserve shared drafts when receipt of a membership change closes replay.
pub(crate) fn hold_membership(
    tx: &rusqlite::Transaction<'_>,
    channel: &str,
    agent: Option<&str>,
) -> Result<(), ErrorBody> {
    hold_channel_work(tx, channel, agent, "membership_revoked")
}

pub(crate) fn hold_channel_work(
    tx: &rusqlite::Transaction<'_>,
    channel: &str,
    agent: Option<&str>,
    reason: &str,
) -> Result<(), ErrorBody> {
    tx.execute(
        "UPDATE task_publications SET state = 'held', reason = ?3
         WHERE state = 'pending' AND destination_binding_id IN (
           SELECT binding_id FROM bindings WHERE channel_id = ?1
             AND (?2 IS NULL OR agent_id = ?2)
         )",
        params![channel, agent, reason],
    )
    .map_err(journal_error)?;
    tx.execute(
        "UPDATE shared_task_outbox SET state = 'held', reason = ?3
         WHERE channel_id = ?1 AND (?2 IS NULL OR agent_id = ?2)
           AND state IN ('pending', 'uncertain')",
        params![channel, agent, reason],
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

pub fn read_anchor(
    db: &Connection,
    binding: &bindings::Context,
    task: &str,
) -> Result<Option<(i64, String)>, ErrorBody> {
    db.query_row(
        "SELECT last_order, last_event_id FROM shared_task_cursors
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3 AND observed_generation = ?4",
        params![
            binding.channel_id,
            binding.agent_id,
            task,
            binding.generation
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(journal_error)
}

pub fn forget_inaccessible(
    db: &Connection,
    binding: &bindings::Context,
    task: &str,
) -> Result<(), ErrorBody> {
    db.execute(
        "DELETE FROM shared_task_cursors WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
        params![binding.channel_id, binding.agent_id, task],
    )
    .map_err(journal_error)?;
    Ok(())
}

pub fn cached(
    db: &Connection,
    binding: &bindings::Context,
    task: &str,
    after: i64,
) -> Result<Option<Value>, ErrorBody> {
    if let Some(at) = local_retired(db, &binding.channel_id, &binding.agent_id, task)? {
        return Ok(Some(json!({
            "version": 1, "task_id": task, "sync_state": "retired",
            "retired_at": at, "events": [], "next_after": after, "has_more": false,
        })));
    }
    let cursor = db
        .query_row(
            "SELECT last_confirmed_at, last_order, observed_generation, brief_json,
                    coverage_through, coverage_complete
         FROM shared_task_cursors WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
            params![binding.channel_id, binding.agent_id, task],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()
        .map_err(journal_error)?;
    let Some((confirmed_at, last_order, observed, brief, covered, complete)) = cursor else {
        return Ok(None);
    };
    if observed != binding.generation {
        return Ok(None);
    }
    let mut stmt = db
        .prepare(
            "SELECT event_json FROM shared_task_received
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3
           AND event_order > ?4 AND event_order <= ?5
         ORDER BY event_order LIMIT 17",
        )
        .map_err(journal_error)?;
    let rows = stmt
        .query_map(
            params![
                binding.channel_id,
                binding.agent_id,
                task,
                after,
                covered.unwrap_or(0)
            ],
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
        "sync_state": "last_confirmed", "history_coverage": "cached_only",
        "cached_through": covered,
        "cached_end_confirmed": complete && covered.is_some_and(|order| order >= last_order),
        "history_gap": covered.is_none_or(|order| after > order),
        "online_restart_after": covered.unwrap_or(0), "local_updates": updates, "brief": brief,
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
                 THEN json_extract(c.brief_json, '$.title') END AS title, c.last_confirmed_at,
            (SELECT COUNT(*) FROM shared_task_outbox q
             WHERE q.channel_id = c.channel_id AND q.agent_id = c.agent_id
               AND q.task_id = c.task_id AND q.state IN ('pending', 'uncertain')),
            (SELECT reason FROM shared_task_outbox q
             WHERE q.channel_id = c.channel_id AND q.agent_id = c.agent_id
               AND q.task_id = c.task_id AND q.state = 'held' ORDER BY sequence DESC LIMIT 1), 0 AS retired
         FROM shared_task_cursors c JOIN channels ch ON ch.channel_id = c.channel_id
         WHERE c.channel_id = ?1 AND c.agent_id = ?2
         UNION ALL
         SELECT task_id, NULL, retired_at, 0, NULL, 1
         FROM shared_task_retirement_local
         WHERE channel_id = ?1 AND agent_id = ?2 AND generation = ?3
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
                    "retired": row.get::<_, bool>(5)?,
                }))
            },
        )
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)?;
    Ok(json!({"tasks": tasks}))
}

pub fn apply_retirement(
    db: &mut Connection,
    binding: &bindings::Context,
    task: &str,
    retired_at: &str,
) -> Result<(), ErrorBody> {
    if retired_at.is_empty() || retired_at.len() > 40 {
        return Err(bad_remote());
    }
    let task = task_memory::id(task)?;
    let tx = db.transaction().map_err(journal_error)?;
    tx.execute(
        "INSERT INTO shared_task_retirement_local
           (channel_id, agent_id, task_id, binding_id, generation, retired_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(channel_id, agent_id, task_id) DO UPDATE SET
           confirmed = CASE WHEN generation = excluded.generation THEN confirmed ELSE 0 END,
           retry_after = CASE WHEN binding_id = excluded.binding_id AND generation = excluded.generation
                              THEN retry_after ELSE 0 END,
           binding_id = excluded.binding_id, generation = excluded.generation,
           retired_at = excluded.retired_at",
        params![
            binding.channel_id,
            binding.agent_id,
            task,
            binding.binding,
            binding.generation,
            retired_at
        ],
    )
    .map_err(journal_error)?;
    // The server receives one confirmation for the device. Clear every
    // projection in this channel before the acknowledging job can run.
    tx.execute(
        "DELETE FROM shared_task_cursors WHERE channel_id = ?1 AND task_id = ?2",
        params![binding.channel_id, task],
    )
    .map_err(journal_error)?;
    tx.execute(
        "UPDATE shared_task_outbox
         SET request_json = CASE WHEN state = 'synced' OR reason = 'stale_revision' THEN '{}' ELSE request_json END,
             state = CASE WHEN state IN ('pending', 'uncertain') THEN 'held' ELSE state END,
             reason = CASE WHEN state IN ('pending', 'uncertain') THEN 'task_retired' ELSE reason END
         WHERE channel_id = ?1 AND task_id = ?2",
        params![binding.channel_id, task],
    ).map_err(journal_error)?;
    tx.commit().map_err(journal_error)
}

fn retired_error() -> ErrorBody {
    ErrorBody::new("task_retired", false, "This shared task was retired.")
}

fn retired_on_device(db: &Connection, channel: &str, task: &str) -> Result<bool, ErrorBody> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM shared_task_retirement_local WHERE channel_id = ?1 AND task_id = ?2)",
        params![channel, task],
        |row| row.get(0),
    ).map_err(journal_error)
}

fn local_retired(
    db: &Connection,
    channel: &str,
    agent: &str,
    task: &str,
) -> Result<Option<String>, ErrorBody> {
    db.query_row(
        "SELECT retired_at FROM shared_task_retirement_local
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
        params![channel, agent, task],
        |row| row.get(0),
    )
    .optional()
    .map_err(journal_error)
}

pub fn eviction(
    db: &mut Connection,
    binding: &bindings::Context,
    task: &str,
    server_state: &Value,
    preview: Option<&str>,
    confirmation: Option<&str>,
) -> Result<Value, ErrorBody> {
    let task = task_memory::id(task)?;
    let tx = db.transaction().map_err(journal_error)?;
    let cursor = tx
        .query_row(
            "SELECT last_order, last_event_id, last_confirmed_at FROM shared_task_cursors
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3
           AND archived = 1 AND observed_generation = ?4",
            params![
                binding.channel_id,
                binding.agent_id,
                task,
                binding.generation
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(journal_error)?;
    let Some((order, anchor, confirmed)) = cursor else {
        return Err(ErrorBody::new(
            "task_cleanup_blocked",
            false,
            "Read a confirmed, archived shared task before evicting its copy.",
        ));
    };
    let outstanding = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM shared_task_outbox
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3 AND state <> 'synced')",
            params![binding.channel_id, binding.agent_id, task],
            |row| row.get::<_, bool>(0),
        )
        .map_err(journal_error)?;
    if outstanding {
        return Err(ErrorBody::new(
            "task_cleanup_blocked",
            false,
            "This device still has an unsettled update for the task.",
        ));
    }
    let digest = format!(
        "{:x}",
        Sha256::digest(
            json!([
                binding.channel_id,
                binding.agent_id,
                binding.generation,
                task,
                order,
                anchor,
                confirmed,
                server_state["lifecycle_revision"],
            ])
            .to_string()
        )
    );
    if let Some(preview) = preview {
        if preview != digest {
            return Err(ErrorBody::new(
                "stale_preview",
                false,
                "Refresh the task and preview eviction again.",
            ));
        }
        if confirmation != Some("EVICT") {
            return Err(ErrorBody::invalid_payload());
        }
        tx.execute(
            "DELETE FROM shared_task_cursors WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
            params![binding.channel_id, binding.agent_id, task],
        ).map_err(journal_error)?;
        tx.execute(
            "UPDATE shared_task_outbox SET request_json = '{}'
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3 AND state = 'synced'",
            params![binding.channel_id, binding.agent_id, task],
        )
        .map_err(journal_error)?;
        tx.commit().map_err(journal_error)?;
        return Ok(json!({"task_id": task, "evicted": true}));
    }
    Ok(
        json!({"task_id": task, "preview": digest, "last_confirmed_at": confirmed, "confirm": "EVICT"}),
    )
}

pub fn observe_archive(
    db: &Connection,
    binding: &bindings::Context,
    task: &str,
    response: &Value,
) -> Result<(), ErrorBody> {
    let archived = response["archived"].as_bool().ok_or_else(bad_remote)?;
    let order = response["last_order"].as_i64().ok_or_else(bad_remote)?;
    let anchor = response["last_event_id"].as_str().ok_or_else(bad_remote)?;
    db.execute(
        "UPDATE shared_task_cursors
         SET archived = (?4 AND last_order = ?5 AND last_event_id = ?6)
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
        params![
            binding.channel_id,
            binding.agent_id,
            task,
            archived,
            order,
            anchor
        ],
    )
    .map_err(journal_error)?;
    Ok(())
}

pub fn confirm_cleanup(
    db: &Connection,
    binding: &bindings::Context,
    task: &str,
) -> Result<(), ErrorBody> {
    db.execute(
        "UPDATE shared_task_retirement_local SET confirmed = 1, binding_id = ?4, generation = ?5
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
        params![
            binding.channel_id,
            binding.agent_id,
            task,
            binding.binding,
            binding.generation
        ],
    )
    .map_err(journal_error)?;
    Ok(())
}

pub struct PendingCleanup {
    pub channel: String,
    pub agent: String,
    pub task: String,
    previous_binding: String,
}

impl PendingCleanup {
    pub fn current_binding(&self, db: &Connection) -> Option<bindings::Context> {
        let mut statement = db
            .prepare(
                "SELECT binding_id FROM bindings
             WHERE channel_id = ?1 AND agent_id = ?2 AND enabled = 1
             ORDER BY binding_id <> ?3, binding_id",
            )
            .ok()?;
        let scope = params![self.channel, self.agent, self.previous_binding];
        let candidates = statement
            .query_map(scope, |row| row.get::<_, String>(0))
            .ok()?;
        candidates
            .filter_map(Result::ok)
            .find_map(|binding| bindings::binding_context(db, &binding).ok())
    }

    pub fn defer(&self, db: &Connection, now: i64) -> rusqlite::Result<usize> {
        db.execute(
            "UPDATE shared_task_retirement_local SET retry_after = ?4
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
            params![self.channel, self.agent, self.task, now.saturating_add(30)],
        )
    }
}

pub fn cleanup_pending(db: &Connection, now: i64) -> rusqlite::Result<Vec<PendingCleanup>> {
    let mut statement = db.prepare(
        "SELECT r.channel_id, r.agent_id, r.task_id, r.binding_id
         FROM shared_task_retirement_local r JOIN channels c ON c.channel_id = r.channel_id
         WHERE r.confirmed = 0 AND r.retry_after <= ?1
           AND c.desired_state = 'running' AND c.detached_at IS NULL
           AND c.observed_state NOT IN ('archived', 'purged', 'membership_revoked')
         ORDER BY r.retry_after, r.task_id, r.channel_id, r.agent_id LIMIT 16",
    )?;
    let rows = statement.query_map([now], |row| {
        Ok(PendingCleanup {
            channel: row.get(0)?,
            agent: row.get(1)?,
            task: row.get(2)?,
            previous_binding: row.get(3)?,
        })
    })?;
    rows.collect()
}

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[test]
    fn an_empty_page_with_a_new_history_floor_discards_only_the_callers_cache() {
        let folder = tempfile::tempdir().unwrap();
        let mut journal =
            crate::journal::Journal::open(folder.path().join("journal.sqlite")).unwrap();
        let channel = uuid::Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO channels (channel_id, name, created_at, updated_at)
             VALUES (?1, 'fixture', 'time', 'time')",
                [&channel],
            )
            .unwrap();
        let task = uuid::Uuid::new_v4().to_string();
        let event = uuid::Uuid::new_v4().to_string();
        let make_page = |floor, events: Value| {
            json!({
                "generation":1,"visible_from_seq":floor,"confirmed_at":"2026-12-31T08:00:00Z",
                "task_id":task,"events":events,"has_more":false,
                "next_after":events.as_array().unwrap().last().and_then(|row| row["order"].as_i64()).unwrap_or(0),
            })
        };
        let initial = make_page(
            1,
            json!([{
                "order":1,"task_id":task,"record":{"source_event_id":event,"text":"Synthetic old record"},
            }]),
        );
        for agent in ["first", "second"] {
            apply_page(
                journal.connection_mut(),
                &channel,
                agent,
                1,
                Some(&task),
                0,
                &initial,
            )
            .unwrap();
        }
        apply_page(
            journal.connection_mut(),
            &channel,
            "first",
            1,
            Some(&task),
            0,
            &make_page(2, json!([])),
        )
        .unwrap();
        let agents = |table| {
            let mut stmt = journal
                .connection()
                .prepare(&format!(
                    "SELECT agent_id FROM {table} WHERE channel_id = ?1 ORDER BY agent_id"
                ))
                .unwrap();
            stmt.query_map([&channel], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(agents("shared_task_cursors"), ["second"]);
        assert_eq!(agents("shared_task_received"), ["second"]);
    }

    #[test]
    fn disconnected_history_cannot_page_across_a_missing_interval() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let db = journal.connection_mut();
        let channel = uuid::Uuid::new_v4().to_string();
        db.execute(
            "INSERT INTO channels (channel_id, name, created_at, updated_at)
             VALUES (?1, 'fixture', 'time', 'time')",
            [&channel],
        )
        .unwrap();
        let scope = bindings::Context {
            channel_id: channel.clone(),
            channel: "fixture".into(),
            agent_id: "agent".into(),
            agent: "agent".into(),
            binding: "binding".into(),
            generation: 1,
            desired: "running".into(),
            root: String::new(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            organisation_id: None,
            connection: None,
        };
        let task = uuid::Uuid::new_v4().to_string();
        let event = |order| {
            json!({
                "order":order,"task_id":task,
                "record":{"source_event_id":uuid::Uuid::new_v4().to_string(),"text":"Synthetic record"},
            })
        };
        let tail = event(70);
        let page = |events: Vec<Value>, head, more| {
            json!({
                "task_id":task,"generation":1,"visible_from_seq":1,"confirmed_at":"time",
                "events":events,"next_after":head,"has_more":more,
            })
        };
        apply_page(
            db,
            &channel,
            "agent",
            1,
            Some(&task),
            0,
            &page(vec![event(9)], 9, true),
        )
        .unwrap();
        apply_page(
            db,
            &channel,
            "agent",
            1,
            Some(&task),
            50,
            &page(vec![tail.clone()], 70, false),
        )
        .unwrap();
        let prefix = cached(db, &scope, &task, 0).unwrap().unwrap();
        assert_eq!(prefix["events"].as_array().unwrap().len(), 1);
        assert_eq!(prefix["cached_through"], 9);
        assert_eq!(prefix["cached_end_confirmed"], false);
        assert_eq!(prefix["online_restart_after"], 9);
        let missing = cached(db, &scope, &task, 50).unwrap().unwrap();
        assert_eq!(missing["events"], json!([]));
        assert_eq!(missing["history_gap"], true);

        apply_page(
            db,
            &channel,
            "agent",
            1,
            Some(&task),
            9,
            &page(vec![event(21), tail], 70, false),
        )
        .unwrap();
        let complete = cached(db, &scope, &task, 9).unwrap().unwrap();
        assert_eq!(complete["events"].as_array().unwrap().len(), 2);
        assert_eq!(complete["cached_through"], 70);
        assert_eq!(complete["cached_end_confirmed"], true);
        assert_eq!(complete["history_gap"], false);

        let mut older = page(vec![], 70, false);
        let known = prefix["events"][0]["record"]["source_event_id"].clone();
        older["visible_head"] = json!({"order":9, "event_id":known});
        assert_eq!(
            apply_page(db, &channel, "agent", 1, Some(&task), 70, &older)
                .unwrap_err()
                .code,
            "server_regression"
        );
        assert!(cached(db, &scope, &task, 0).unwrap().is_none());
        let mut rebuilt = page(vec![prefix["events"][0].clone()], 9, false);
        rebuilt["visible_head"] = older["visible_head"].clone();
        apply_page(db, &channel, "agent", 1, Some(&task), 0, &rebuilt).unwrap();
        let restored = cached(db, &scope, &task, 0).unwrap().unwrap();
        assert_eq!(restored["events"].as_array().unwrap().len(), 1);
        assert_eq!(restored["cached_through"], 9);
    }

    #[test]
    fn retirement_acknowledgement_retries_from_the_same_agent_in_a_rebound_checkout() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let db = journal.connection_mut();
        let channel = uuid::Uuid::new_v4().to_string();
        let agent = uuid::Uuid::new_v4().to_string();
        let first = uuid::Uuid::new_v4().to_string();
        let replacement = uuid::Uuid::new_v4().to_string();
        let task = uuid::Uuid::new_v4().to_string();
        let old_root = tempfile::tempdir().unwrap();
        let new_root = tempfile::tempdir().unwrap();
        db.execute(
            "INSERT INTO channels (channel_id,name,desired_state,created_at,updated_at)
             VALUES (?1,'fixture','running','time','time')",
            [&channel],
        )
        .unwrap();
        db.execute(
            "INSERT INTO agents (agent_id, display_name, created_at) VALUES (?1,'agent','time')",
            [&agent],
        )
        .unwrap();
        db.execute(
            "INSERT INTO memberships (channel_id,agent_id,display_name,joined_at)
             VALUES (?1,?2,'agent','time')",
            params![channel, agent],
        )
        .unwrap();
        for (id, root) in [(&first, &old_root), (&replacement, &new_root)] {
            let path = root.path().canonicalize().unwrap();
            db.execute(
                "INSERT INTO bindings (binding_id,channel_id,agent_id,canonical_root,created_at)
                 VALUES (?1,?2,?3,?4,'time')",
                params![id, channel, agent, path.to_str().unwrap()],
            )
            .unwrap();
        }
        let origin = bindings::binding_context(db, &first).unwrap();
        apply_retirement(db, &origin, &task, "time").unwrap();
        db.execute(
            "UPDATE bindings SET enabled = 0 WHERE binding_id = ?1",
            [&first],
        )
        .unwrap();
        db.execute(
            "UPDATE channels SET generation = 2 WHERE channel_id = ?1",
            [&channel],
        )
        .unwrap();

        let mut due = cleanup_pending(db, 0).unwrap();
        assert_eq!(due.len(), 1);
        let pending = due.remove(0);
        assert_eq!(pending.task, task);
        pending.defer(db, 0).unwrap();
        assert!(cleanup_pending(db, 29).unwrap().is_empty());
        let routed = pending.current_binding(db).expect("current scoped binding");
        assert_eq!(routed.binding, replacement);
        assert_eq!(routed.generation, 2);
        confirm_cleanup(db, &routed, &task).unwrap();
        assert!(cleanup_pending(db, 30).unwrap().is_empty());
    }

    #[test]
    fn device_retirement_clears_both_agents_and_refuses_a_delayed_read() {
        let folder = tempfile::tempdir().unwrap();
        let mut journal =
            crate::journal::Journal::open(folder.path().join("journal.sqlite")).unwrap();
        let db = journal.connection_mut();
        let channel = uuid::Uuid::new_v4().to_string();
        db.execute(
            "INSERT INTO channels (channel_id, name, created_at, updated_at)
                    VALUES (?1, 'fixture', 'time', 'time')",
            [&channel],
        )
        .unwrap();
        let task = uuid::Uuid::new_v4().to_string();
        let event = uuid::Uuid::new_v4().to_string();
        let page = json!({"generation":1,"visible_from_seq":1,"confirmed_at":"time",
            "task_id":task,"next_after":1,"has_more":false,"events":[{"order":1,"task_id":task,
                "record":{"source_event_id":event,"text":"Synthetic shared record"}}]});
        for agent in ["first", "second"] {
            apply_page(db, &channel, agent, 1, Some(&task), 0, &page).unwrap();
        }
        let binding = bindings::Context {
            channel_id: channel.clone(),
            channel: "fixture".into(),
            generation: 1,
            agent_id: "first".into(),
            agent: "first".into(),
            binding: "binding".into(),
            desired: "running".into(),
            root: String::new(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            organisation_id: None,
            connection: None,
        };
        apply_retirement(db, &binding, &task, "time").unwrap();
        assert_eq!(
            apply_page(db, &channel, "second", 1, Some(&task), 0, &page)
                .unwrap_err()
                .code,
            "task_retired"
        );
        let count: i64 = db
            .query_row("SELECT count(*) FROM shared_task_received", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        assert!(
            local_retired(db, &channel, "second", &task)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_next_due_window_skips_the_examined_prefix_and_respects_task_order() {
        let folder = tempfile::tempdir().unwrap();
        let journal = crate::journal::Journal::open(folder.path().join("journal.sqlite")).unwrap();
        let db = journal.connection();
        let channel = uuid::Uuid::new_v4().to_string();
        db.execute(
            "INSERT INTO channels (channel_id, name, created_at, updated_at)
                    VALUES (?1, 'fixture', 'time', 'time')",
            [&channel],
        )
        .unwrap();
        for slot in 0..34 {
            let task = slot.min(32).to_string();
            db.execute(
                "INSERT INTO shared_task_outbox
                (channel_id, agent_id, binding_id, task_id, operation_id, payload_digest,
                 generation, request_json, state, saved_at)
                VALUES (?3, 'agent', 'binding', ?1, ?2, '', 1, '{}', 'pending', 'time')",
                params![task, slot.to_string(), channel],
            )
            .unwrap();
        }
        let first = pending(db, 0, 0).unwrap();
        assert_eq!(first.len(), 32);
        let epoch = uuid::Uuid::new_v4().to_string();
        let different_epoch = uuid::Uuid::new_v4().to_string();
        record_restore_epoch(db, "0", &json!({"restore_epoch": epoch})).unwrap();
        assert!(record_restore_epoch(db, "0", &json!({"restore_epoch": different_epoch})).is_err());
        assert_eq!(
            pending(db, 0, 0).unwrap()[0].request["restore_epoch"],
            epoch
        );
        let next = pending(db, 0, first.last().unwrap().sequence).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].operation, "32");
        db.execute(
            "UPDATE shared_task_outbox SET agent_id = 'other' WHERE operation_id = '32'",
            [],
        )
        .unwrap();
        let tx = db.unchecked_transaction().unwrap();
        hold_membership(&tx, &channel, Some("agent")).unwrap();
        tx.commit().unwrap();
        let remaining = pending(db, 0, 0).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].operation, "32");
    }
}
