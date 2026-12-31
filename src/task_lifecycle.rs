//! Operator-controlled local archive and revision-bound removal.
use crate::{bindings, domain::ErrorBody, task_memory};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

struct RemovalPreview {
    title: String,
    archive_revision: i64,
    archived: bool,
    events: i64,
    proposals: i64,
}

fn journal_error(_: rusqlite::Error) -> ErrorBody {
    bindings::journal_error()
}

pub(crate) fn unavailable(
    db: &Connection,
    channel: &str,
    task: &str,
) -> Result<ErrorBody, ErrorBody> {
    let removed_at = db
        .query_row(
            "SELECT removed_at FROM task_removals WHERE channel_id = ?1 AND task_id = ?2",
            params![channel, task],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(journal_error)?;
    Ok(match removed_at {
        Some(at) => ErrorBody::new("task_removed", false, "This local task was removed.")
            .with_details(json!({"removed_at": at})),
        None => ErrorBody::new(
            "not_found",
            false,
            "This task is unavailable in the bound project.",
        ),
    })
}

pub(crate) fn require_writable(
    db: &Connection,
    channel: &str,
    task: &str,
) -> Result<(), ErrorBody> {
    let archived = db
        .query_row(
            "SELECT archived FROM tasks WHERE channel_id = ?1 AND task_id = ?2",
            params![channel, task],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map_err(journal_error)?;
    match archived {
        Some(false) => Ok(()),
        Some(true) => Err(ErrorBody::new(
            "task_archived",
            false,
            "Reopen the archived task before saving new updates.",
        )),
        None => Err(unavailable(db, channel, task)?),
    }
}

pub(crate) fn operation_removed(
    db: &Connection,
    channel: &str,
    operation: &str,
) -> Result<(), ErrorBody> {
    let removed = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM removed_task_operations WHERE channel_id = ?1 AND operation_id = ?2)",
        params![channel, operation],
        |row| row.get::<_, bool>(0),
    ).map_err(journal_error)?;
    if removed {
        return Err(ErrorBody::new(
            "task_operation_removed",
            false,
            "This operation belonged to removed local task history.",
        ));
    }
    Ok(())
}

pub(crate) fn set_archived(
    db: &mut Connection,
    channel: &str,
    task: &str,
    expected: i64,
    archived: bool,
) -> Result<Value, ErrorBody> {
    let task = task_memory::id(task)?;
    let tx = db.transaction().map_err(journal_error)?;
    let current = tx
        .query_row(
            "SELECT archive_revision, archived FROM tasks WHERE channel_id = ?1 AND task_id = ?2",
            params![channel, task],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()
        .map_err(journal_error)?;
    let Some((revision, was_archived)) = current else {
        return Err(unavailable(&tx, channel, &task)?);
    };
    if revision != expected {
        return Err(stale());
    }
    let next = if was_archived == archived {
        revision
    } else {
        let next = revision
            .checked_add(1)
            .ok_or_else(bindings::journal_error)?;
        tx.execute(
            "UPDATE tasks SET archive_revision = ?3, archived = ?4 WHERE channel_id = ?1 AND task_id = ?2",
            params![channel, task, next, archived],
        ).map_err(journal_error)?;
        next
    };
    tx.commit().map_err(journal_error)?;
    Ok(json!({"task_id": task, "archived": archived, "archive_revision": next}))
}

fn stale() -> ErrorBody {
    ErrorBody::new(
        "stale_revision",
        false,
        "The task changed. Refresh it and review the current state.",
    )
}

fn preview(db: &Connection, channel: &str, task: &str) -> Result<RemovalPreview, ErrorBody> {
    let result = db.query_row(
        "SELECT title, archive_revision, archived,
            (SELECT COUNT(*) FROM task_events e WHERE e.channel_id = t.channel_id AND e.task_id = t.task_id),
            (SELECT COUNT(*) FROM task_brief_edits b WHERE b.channel_id = t.channel_id AND b.task_id = t.task_id)
         FROM tasks t WHERE channel_id = ?1 AND task_id = ?2",
        params![channel, task],
        |row| Ok(RemovalPreview {
            title: row.get(0)?, archive_revision: row.get(1)?, archived: row.get(2)?,
            events: row.get(3)?, proposals: row.get(4)?,
        }),
    ).optional().map_err(journal_error)?;
    let Some(result) = result else {
        return Err(unavailable(db, channel, task)?);
    };
    if crate::task_publication::state(db, channel, task)?.is_some() {
        return Err(ErrorBody::new(
            "pending_work",
            false,
            "Use shared task controls for a task that was shared.",
        ));
    }
    if !result.archived {
        return Err(ErrorBody::new(
            "task_active",
            false,
            "Archive the task before previewing removal.",
        ));
    }
    Ok(result)
}

pub(crate) fn preview_removal(
    db: &Connection,
    channel: &str,
    task: &str,
) -> Result<Value, ErrorBody> {
    let task = task_memory::id(task)?;
    let preview = preview(db, channel, &task)?;
    Ok(json!({
        "task_id": task, "title": preview.title, "archive_revision": preview.archive_revision,
        "event_count": preview.events, "proposal_count": preview.proposals,
        "confirm": "REMOVE", "scope": "local_only",
    }))
}

pub(crate) fn remove(
    db: &mut Connection,
    channel: &str,
    task: &str,
    expected: i64,
    confirmation: &str,
) -> Result<Value, ErrorBody> {
    if confirmation != "REMOVE" || expected <= 0 {
        return Err(ErrorBody::invalid_payload());
    }
    let task = task_memory::id(task)?;
    let tx = db.transaction().map_err(journal_error)?;
    let preview = preview(&tx, channel, &task)?;
    if preview.archive_revision != expected {
        return Err(stale());
    }

    let at = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    tx.execute(
        "INSERT INTO task_removals (channel_id, task_id, removed_at) VALUES (?1, ?2, ?3)",
        params![channel, task, at],
    )
    .map_err(journal_error)?;
    tx.execute(
        "INSERT INTO removed_task_operations (channel_id, task_id, operation_id)
         SELECT channel_id, task_id, operation_id FROM task_events WHERE channel_id = ?1 AND task_id = ?2
         UNION ALL
         SELECT channel_id, task_id, operation_id FROM task_brief_edits WHERE channel_id = ?1 AND task_id = ?2",
        params![channel, task],
    ).map_err(journal_error)?;
    tx.execute(
        "DELETE FROM tasks WHERE channel_id = ?1 AND task_id = ?2",
        params![channel, task],
    )
    .map_err(journal_error)?;
    tx.commit().map_err(journal_error)?;
    Ok(json!({"task_id": task, "removed_at": at, "scope": "local_only"}))
}
