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

struct RecordedShare {
    operation: String,
    binding: String,
    profile: String,
    remote: String,
    generation: i64,
    payload: String,
    state: String,
    reason: Option<String>,
    preview_digest: Option<String>,
    source_binding: Option<String>,
}

fn share_conflict() -> ErrorBody {
    ErrorBody::new(
        "operation_conflict",
        false,
        "This task already has a share to reconcile.",
    )
}

fn match_choice(choice: &Choice, body: &Value) -> Result<(), ErrorBody> {
    let mut requested = choice
        .event_ids
        .iter()
        .map(|id| task_memory::id(id))
        .collect::<Result<Vec<_>, _>>()?;
    requested.sort_unstable();
    let records = body["records"]
        .as_array()
        .ok_or_else(bindings::journal_error)?;
    let mut recorded = records
        .iter()
        .skip(1)
        .map(|record| {
            record["source_event_id"]
                .as_str()
                .ok_or_else(bindings::journal_error)
        })
        .collect::<Result<Vec<_>, _>>()?;
    recorded.sort_unstable();
    if requested.iter().map(String::as_str).eq(recorded) {
        Ok(())
    } else {
        Err(share_conflict())
    }
}

pub fn confirm(
    connection: &mut Connection,
    source: &bindings::Context,
    destination: &bindings::Context,
    choice: Choice,
    expected: &str,
    confirmation: &str,
) -> Result<Preview, ErrorBody> {
    if confirmation != "SHARE" || choice.event_ids.len() > MAX_SELECTED_UPDATES {
        return Err(ErrorBody::invalid_payload());
    }
    let task_id = task_memory::id(&choice.task_id)?;
    let operation_id = task_memory::id(&choice.operation_id)?;
    let tx = connection.transaction().map_err(journal_error)?;
    let existing = tx
        .query_row(
            "SELECT operation_id, destination_binding_id, profile_id, remote_channel_id,
                generation, payload_json, state, reason, preview_digest, source_binding_id
             FROM task_publications WHERE channel_id = ?1 AND task_id = ?2",
            params![source.channel_id, task_id],
            |row| {
                Ok(RecordedShare {
                    operation: row.get(0)?,
                    binding: row.get(1)?,
                    profile: row.get(2)?,
                    remote: row.get(3)?,
                    generation: row.get(4)?,
                    payload: row.get(5)?,
                    state: row.get(6)?,
                    reason: row.get(7)?,
                    preview_digest: row.get(8)?,
                    source_binding: row.get(9)?,
                })
            },
        )
        .optional()
        .map_err(journal_error)?;
    if let Some(existing) = existing {
        if existing.operation != operation_id
            || existing.binding != destination.binding
            || choice.destination_binding != destination.binding
            || destination.profile_id.as_deref() != Some(&existing.profile)
            || destination.remote_channel_id.as_deref() != Some(&existing.remote)
        {
            return Err(share_conflict());
        }
        let body: Value =
            serde_json::from_str(&existing.payload).map_err(|_| bindings::journal_error())?;
        match (
            existing.preview_digest.as_deref(),
            existing.source_binding.as_deref(),
        ) {
            (Some(digest), Some(binding)) if digest == expected && binding == source.binding => {
                match_choice(&choice, &body)?;
            }
            (None, None) => {
                let fresh = preview(&tx, source, destination, choice)?;
                if fresh.digest != expected || fresh.body != body {
                    return Err(share_conflict());
                }
            }
            _ => return Err(share_conflict()),
        }
        if existing.state == "held" {
            return Err(ErrorBody::new(
                "task_share_held",
                false,
                "This share is held. Refresh the task to see its current state.",
            )
            .with_operation_id(operation_id)
            .with_details(json!({"reason": existing.reason})));
        }
        if existing.state == "pending" {
            task_lifecycle::require_writable(&tx, &source.channel_id, &task_id)?;
            if destination.desired != "running" || destination.generation != existing.generation {
                return Err(ErrorBody::stale_generation().with_operation_id(operation_id));
            }
        }
        return Ok(Preview {
            task_id,
            operation_id,
            digest: expected.to_owned(),
            remote_channel: existing.remote,
            profile: existing.profile,
            generation: existing.generation,
            body,
        });
    }
    let preview = preview(&tx, source, destination, choice)?;
    if preview.digest != expected {
        return Err(ErrorBody::new(
            "stale_preview",
            false,
            "The task or destination changed. Review a new share preview.",
        ));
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
            remote_channel_id, generation, operation_id, payload_json, state, created_at, preview_digest, source_binding_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?11)",
        params![
            source.channel_id,
            preview.task_id,
            destination.binding,
            preview.profile,
            preview.remote_channel,
            preview.generation,
            preview.operation_id,
            preview.body.to_string(),
            created_at,
            preview.digest,
            source.binding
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

pub fn record_restore_epoch(
    db: &Connection,
    operation: &str,
    response: &Value,
) -> Result<(), ErrorBody> {
    let uncertain = || ErrorBody::uncertain_outcome().with_operation_id(operation);
    let epoch = response["restore_epoch"].as_str().ok_or_else(uncertain)?;
    if uuid::Uuid::parse_str(epoch).is_err() {
        return Err(uncertain());
    }
    let updated = db
        .execute(
            "UPDATE task_publications
         SET payload_json = json_set(payload_json, '$.restore_epoch', ?2)
         WHERE operation_id = ?1 AND state = 'pending'
           AND (json_extract(payload_json, '$.restore_epoch') IS NULL
                OR json_extract(payload_json, '$.restore_epoch') = ?2)",
            params![operation, epoch],
        )
        .map_err(journal_error)?;
    if updated == 1 {
        Ok(())
    } else {
        Err(uncertain())
    }
}

pub fn recorded_receipt(db: &Connection, operation: &str) -> Result<Option<Value>, ErrorBody> {
    db.query_row(
        "SELECT receipt_json FROM task_publications WHERE operation_id = ?1 AND state = 'synced'",
        [operation],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(journal_error)?
    .map(|body| serde_json::from_str(&body).map_err(|_| bindings::journal_error()))
    .transpose()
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
    let updated = db
        .execute(
            "UPDATE task_publications SET state = 'synced', reason = NULL, receipt_json = ?4
         WHERE operation_id = ?1 AND task_id = ?2 AND generation = ?3 AND state = 'pending'",
            params![operation, task, generation, receipt.to_string()],
        )
        .map_err(journal_error)?;
    if updated == 1 || recorded_receipt(db, operation)?.as_ref() == Some(receipt) {
        Ok(())
    } else {
        Err(ErrorBody::uncertain_outcome().with_operation_id(operation))
    }
}

pub fn hold(db: &Connection, operation: &str, reason: &str) -> Result<(), ErrorBody> {
    db.execute(
        "UPDATE task_publications SET state = 'held', reason = ?2
         WHERE operation_id = ?1 AND state = 'pending'",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_retry_keeps_approved_content_and_cannot_resend_held_work() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let db = journal.connection_mut();
        let channel = "00000000-0000-4000-8000-000000000041";
        let task = uuid::Uuid::new_v4().to_string();
        let operation = uuid::Uuid::new_v4().to_string();
        db.execute(
            "INSERT INTO channels (channel_id, name, created_at, updated_at)
             VALUES (?1, 'synthetic', 'time', 'time')",
            [channel],
        )
        .unwrap();
        db.execute(
            "INSERT INTO tasks (task_id, channel_id, title, goal) VALUES (?1, ?2, 'Synthetic task', 'Review')",
            params![task, channel],
        ).unwrap();
        let source = bindings::Context {
            channel_id: channel.into(),
            channel: "synthetic".into(),
            generation: 1,
            agent_id: "author".into(),
            agent: "author".into(),
            binding: "source".into(),
            desired: "running".into(),
            root: String::new(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            organisation_id: None,
            connection: None,
        };
        let mut destination = source.clone();
        destination.binding = "destination".into();
        destination.profile_id = Some("profile".into());
        destination.remote_channel_id = Some("remote".into());
        let choice = || Choice {
            operation_id: operation.clone(),
            task_id: task.clone(),
            destination_binding: destination.binding.clone(),
            event_ids: Vec::new(),
        };
        let plan = preview(db, &source, &destination, choice()).unwrap();
        confirm(db, &source, &destination, choice(), &plan.digest, "SHARE").unwrap();
        db.execute(
            "UPDATE tasks SET goal = 'Private edit' WHERE task_id = ?1",
            [&task],
        )
        .unwrap();
        let replay = confirm(db, &source, &destination, choice(), &plan.digest, "SHARE").unwrap();
        assert_eq!(replay.body, plan.body);
        assert_eq!(pending(db, 0, None).unwrap()[0].body, plan.body);
        let mut changed = choice();
        changed.event_ids.push(uuid::Uuid::new_v4().to_string());
        let error = confirm(db, &source, &destination, changed, &plan.digest, "SHARE")
            .err()
            .expect("changed selection must be refused");
        assert_eq!(error.code, "operation_conflict");

        let epoch = uuid::Uuid::new_v4().to_string();
        record_restore_epoch(db, &operation, &json!({"restore_epoch": epoch})).unwrap();
        let changed_epoch = uuid::Uuid::new_v4().to_string();
        assert!(
            record_restore_epoch(db, &operation, &json!({"restore_epoch": changed_epoch})).is_err()
        );
        assert_eq!(
            pending(db, 0, None).unwrap()[0].body["restore_epoch"],
            epoch
        );

        hold(db, &operation, "grant_revoked").unwrap();
        let confirmation = confirm(db, &source, &destination, choice(), &plan.digest, "SHARE");
        let error = confirmation
            .err()
            .expect("held publication must be refused");
        assert_eq!(error.code, "task_share_held");
        assert_eq!(error.operation_id.as_deref(), Some(operation.as_str()));
        assert_eq!(error.details.unwrap()["reason"], "grant_revoked");
        assert!(pending(db, 0, None).unwrap().is_empty());
    }
}
