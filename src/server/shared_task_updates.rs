//! F-075 append and brief compare-and-set behavior for shared tasks.
use super::shared_tasks::{self, Record};
use crate::server::{
    context::AuthContext,
    error::AuthError,
    events::rfc3339_utc,
    membership::{self, ChannelState},
    sessions,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::SystemTime;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    order: i64,
    event_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    restore_epoch: Option<String>,
    operation_id: String,
    session_id: String,
    generation: i64,
    record: Record,
    expected_brief_revision: Option<i64>,
    anchor: Anchor,
}

fn db_error(_: rusqlite::Error) -> AuthError {
    AuthError::Internal
}

fn receipt(
    task: &str,
    operation: &str,
    generation: i64,
    order: i64,
    at: &str,
    status: &str,
    revision: Option<i64>,
) -> Value {
    json!({
        "task_id": task, "operation_id": operation, "generation": generation,
        "order": order, "recorded_at": at, "outcome": status, "brief_revision": revision,
    })
}

pub fn append(
    db: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    task_id: &str,
    request: Update,
    restore_epoch: uuid::Uuid,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let task = shared_tasks::uuid(task_id)?;
    let operation = shared_tasks::uuid(&request.operation_id)?;
    let session = shared_tasks::uuid(&request.session_id)?;
    let expected_epoch = request
        .restore_epoch
        .as_deref()
        .map(|value| uuid::Uuid::parse_str(value).map_err(|_| AuthError::InvalidPayload))
        .transpose()?;
    let anchor_event = shared_tasks::uuid(&request.anchor.event_id)?;
    if request.generation <= 0 || request.anchor.order <= 0 {
        return Err(AuthError::InvalidPayload);
    }
    let (record, body) = shared_tasks::encode_record(request.record)?;
    let is_brief = record.kind == "brief";
    let expected = request.expected_brief_revision;
    if is_brief != expected.is_some() || expected.is_some_and(|revision| revision <= 0) {
        return Err(AuthError::InvalidPayload);
    }
    let digest_data = json!([
        task,
        request.generation,
        body,
        expected,
        request.anchor.order,
        anchor_event
    ]);
    let digest = format!("{:x}", Sha256::digest(digest_data.to_string()));
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    membership::require_active_member(&tx, context)?;
    let channel = shared_tasks::channel(&tx, context, channel_id)?;
    let actor = shared_tasks::actor(&tx, context, &channel.channel_id, &session)?;
    if let Some((visibility, _)) =
        super::shared_task_retention::retired(&tx, &channel.channel_id, &task)?
    {
        return Err(if visibility >= actor.visible_from_seq {
            AuthError::ContentUnavailable
        } else {
            AuthError::NotFound
        });
    }
    if let Some((previous, order, at, outcome, revision)) = tx
        .query_row(
            "SELECT payload_digest, last_order, recorded_at, outcome, brief_revision
         FROM shared_task_receipts
         WHERE channel_id = ?1 AND operation_id = ?2 AND account_id = ?3 AND device_id = ?4
           AND agent_id = ?5 AND visibility_seq >= ?6",
            params![
                channel.channel_id,
                operation,
                context.account_id,
                context.device_id,
                actor.agent_id,
                actor.visible_from_seq
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(db_error)?
    {
        if previous != digest {
            return Err(AuthError::OperationConflict);
        }
        return Ok(receipt(
            &task,
            &operation,
            request.generation,
            order,
            &at,
            &outcome,
            revision,
        ));
    }
    if expected_epoch.is_some_and(|expected| expected != restore_epoch) {
        return Err(AuthError::ServerRegression);
    }
    if channel.state != ChannelState::Open || channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    if channel.generation != request.generation {
        return Err(AuthError::StaleGeneration);
    }
    shared_tasks::live(&actor, now)?;
    let current: Option<(i64, bool)> = tx
        .query_row(
            "SELECT brief_revision, archived FROM shared_tasks t WHERE channel_id = ?1 AND task_id = ?2
         AND EXISTS (SELECT 1 FROM shared_task_events e WHERE e.channel_id = t.channel_id
                      AND e.task_id = t.task_id AND e.visibility_seq >= ?3)",
            params![channel.channel_id, task, actor.visible_from_seq],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((current, archived)) = current else {
        return Err(AuthError::NotFound);
    };
    if archived {
        return Err(AuthError::ChannelNotOpen);
    }
    let still_known: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM shared_task_events WHERE channel_id = ?1 AND task_id = ?2
             AND event_order = ?3 AND source_event_id = ?4 AND visibility_seq >= ?5)",
            params![
                channel.channel_id,
                task,
                request.anchor.order,
                anchor_event,
                actor.visible_from_seq
            ],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !still_known {
        // The same order can be used again after restoring a database. Check
        // the identity attached to the cursor before replaying any write.
        return Err(AuthError::ServerRegression);
    }
    let duplicate: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM shared_task_receipts WHERE channel_id = ?1 AND operation_id = ?2)
           OR EXISTS(SELECT 1 FROM shared_task_events WHERE channel_id = ?1 AND task_id = ?3 AND source_event_id = ?4)",
        params![channel.channel_id, operation, task, record.source_event_id],
        |row| row.get(0),
    ).map_err(db_error)?;
    if duplicate {
        return Err(AuthError::OperationConflict);
    }

    let applied = expected.map(|requested| requested == current);
    let revision = if applied == Some(true) {
        let next = current.checked_add(1).ok_or(AuthError::Internal)?;
        tx.execute(
            "UPDATE shared_tasks SET brief_revision = ?3 WHERE channel_id = ?1 AND task_id = ?2",
            params![channel.channel_id, task, next],
        )
        .map_err(db_error)?;
        next
    } else {
        current
    };
    let outcome = if applied == Some(false) {
        "stale_revision"
    } else {
        "committed"
    };
    let author =
        sessions::attribution_as(&tx, context, &channel.channel_id, Some(&actor.agent_id))?;
    let attribution = json!({
        "account_id": author.account_id, "device_id": author.device_id, "agent_id": actor.agent_id,
        "agent": author.agent_name, "session_id": session,
    })
    .to_string();
    let at = rfc3339_utc(now);
    tx.execute(
        "INSERT INTO shared_task_events (channel_id, task_id, source_event_id, visibility_seq,
            generation, kind, record_json, author_json, recorded_at, brief_applied, brief_revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            channel.channel_id,
            task,
            record.source_event_id,
            channel.head_seq,
            request.generation,
            record.kind,
            body,
            attribution,
            at,
            applied,
            is_brief.then_some(revision)
        ],
    )
    .map_err(db_error)?;
    let order = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO shared_task_receipts (channel_id, task_id, operation_id, account_id, device_id, agent_id,
            payload_digest, first_order, last_order, visibility_seq, generation, recorded_at, outcome, brief_revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![channel.channel_id, task, operation, context.account_id, context.device_id, actor.agent_id,
                digest, order, channel.head_seq, request.generation, at, outcome, is_brief.then_some(revision)],
    ).map_err(db_error)?;
    if outcome == "committed" && (is_brief || record.kind == "blocker") {
        super::project_broker::enqueue_notice(
            &tx,
            context,
            super::project_broker::Notice {
                channel: &channel.channel_id,
                original_agent: &actor.agent_id,
                reviewer: None,
                id: &operation,
                body: "An agent updated a shared task in the project.",
                source: json!({"kind":"task","task_id":task,"event_order":order,"original_agent_id":actor.agent_id}),
                visibility: channel.head_seq,
            },
            now,
        )?;
    }
    tx.commit().map_err(db_error)?;
    Ok(receipt(
        &task,
        &operation,
        request.generation,
        order,
        &at,
        outcome,
        is_brief.then_some(revision),
    ))
}
