//! Authorised shared-task lifecycle and content-free restore records.
use super::context::AuthContext;
use super::error::AuthError;
use super::events::rfc3339_utc;
use super::membership;
use super::shared_tasks;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::SystemTime;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub action: String,
    pub session_id: String,
    pub preview: Option<String>,
    pub confirm: Option<String>,
}

fn db_error(_: rusqlite::Error) -> AuthError {
    AuthError::Internal
}

pub fn retired(
    db: &Connection,
    channel: &str,
    task: &str,
) -> Result<Option<(i64, String)>, AuthError> {
    db.query_row(
        "SELECT visibility_seq, retired_at FROM shared_task_retirements
         WHERE channel_id = ?1 AND task_id = ?2",
        params![channel, task],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(db_error)
}

pub fn apply(
    db: &Connection,
    channel: &str,
    org: &str,
    task: &str,
    visibility: i64,
    at: &str,
) -> Result<(), AuthError> {
    db.execute(
        "INSERT INTO shared_task_retirements (channel_id, org_id, task_id, visibility_seq, retired_at)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (channel_id, task_id) DO NOTHING",
        params![channel, org, task, visibility, at],
    )
    .map_err(db_error)?;
    db.execute(
        "UPDATE shared_task_events SET record_json = '{}'
         WHERE channel_id = ?1 AND task_id = ?2 AND record_json <> '{}'",
        params![channel, task],
    )
    .map_err(db_error)?;
    Ok(())
}

pub fn manage(
    db: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    task_id: &str,
    request: Request,
    legal_hold: bool,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let task = shared_tasks::uuid(task_id)?;
    let session = shared_tasks::uuid(&request.session_id)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    membership::require_active_member(&tx, context)?;
    let channel = shared_tasks::channel(&tx, context, channel_id)?;
    let actor = shared_tasks::actor(&tx, context, channel_id, &session)?;
    shared_tasks::live(&actor, now)?;
    let at = rfc3339_utc(now);
    if request.action == "acknowledge" {
        if request.preview.is_some() || request.confirm.is_some() {
            return Err(AuthError::InvalidPayload);
        }
        let Some((visibility, _)) = retired(&tx, channel_id, &task)? else {
            return Err(AuthError::NotFound);
        };
        if visibility < actor.visible_from_seq {
            return Err(AuthError::NotFound);
        }
        tx.execute(
            "INSERT INTO shared_task_cleanup_receipts (channel_id, task_id, device_id, confirmed_at)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (channel_id, task_id, device_id) DO NOTHING",
            params![channel_id, task, context.device_id, at],
        ).map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        return Ok(json!({"task_id": task, "cleanup": "confirmed"}));
    }
    let can_manage = match membership::require_human_member(&tx, context)
        .and_then(|()| membership::require_channel_admin(&tx, context, channel_id))
    {
        Ok(()) => true,
        Err(AuthError::Forbidden) => false,
        Err(error) => return Err(error),
    };
    if request.action != "status" && !can_manage {
        return Err(AuthError::Forbidden);
    }
    if let Some((visibility, at)) = retired(&tx, channel_id, &task)? {
        if visibility < actor.visible_from_seq {
            return Err(AuthError::NotFound);
        }
        if !matches!(request.action.as_str(), "status" | "retire") {
            return Err(AuthError::ContentUnavailable);
        }
        let result = if can_manage {
            cleanup_status(&tx, channel_id, &task, visibility, &at)?
        } else {
            json!({"task_id": task, "retired": true, "retired_at": at})
        };
        tx.commit().map_err(db_error)?;
        return Ok(result);
    }
    let (archived, revision, order, visibility, count): (bool, i64, i64, i64, i64) = tx
        .query_row(
            "SELECT t.archived, t.lifecycle_revision, MAX(e.event_order), MAX(e.visibility_seq), COUNT(*)
             FROM shared_tasks t JOIN shared_task_events e
                  ON e.channel_id = t.channel_id AND e.task_id = t.task_id
             WHERE t.channel_id = ?1 AND t.task_id = ?2 AND e.visibility_seq >= ?3
             GROUP BY t.channel_id, t.task_id",
            params![channel_id, task, actor.visible_from_seq],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).optional().map_err(db_error)?.ok_or(AuthError::NotFound)?;
    let source_event: String = tx
        .query_row(
            "SELECT source_event_id FROM shared_task_events
         WHERE channel_id = ?1 AND task_id = ?2 AND event_order = ?3",
            params![channel_id, task, order],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if request.action == "status" {
        return Ok(
            json!({"task_id": task, "archived": archived, "retired": false,
            "can_manage": can_manage, "last_order": order, "last_event_id": source_event,
            "lifecycle_revision": revision}),
        );
    }
    if channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    let result = match request.action.as_str() {
        "archive" | "reopen" => {
            if request.preview.is_some() || request.confirm.is_some() {
                return Err(AuthError::InvalidPayload);
            }
            let archived = request.action == "archive";
            tx.execute(
                "UPDATE shared_tasks SET archived = ?3, lifecycle_revision = lifecycle_revision + 1
                 WHERE channel_id = ?1 AND task_id = ?2 AND archived <> ?3",
                params![channel_id, task, archived],
            )
            .map_err(db_error)?;
            json!({"task_id": task, "archived": archived, "retired": false,
                "can_manage": can_manage, "last_order": order, "last_event_id": source_event})
        }
        "preview" | "retire" => {
            if legal_hold {
                return Err(AuthError::PurgeBlocked {
                    reason: "legal_hold",
                    earliest_purge_at: None,
                });
            }
            let hidden = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM shared_task_events
                 WHERE channel_id = ?1 AND task_id = ?2 AND visibility_seq < ?3)",
                    params![channel_id, task, actor.visible_from_seq],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(db_error)?;
            if hidden {
                return Err(AuthError::Forbidden);
            }
            if !archived {
                return Err(AuthError::LifecycleConflict {
                    phase: "active_task".to_owned(),
                });
            }
            let digest = format!(
                "{:x}",
                Sha256::digest(
                    json!([
                        channel_id,
                        task,
                        channel.generation,
                        revision,
                        order,
                        context.account_id,
                        context.device_id
                    ])
                    .to_string()
                )
            );
            if request.action == "preview" {
                json!({"task_id": task, "preview": digest, "visible_records": count, "confirm": "RETIRE"})
            } else {
                if request.preview.as_deref() != Some(digest.as_str()) {
                    return Err(AuthError::StalePreview {
                        reason: "revision_changed",
                    });
                }
                if request.confirm.as_deref() != Some("RETIRE") {
                    return Err(AuthError::InvalidPayload);
                }
                apply(&tx, channel_id, &context.org.org_id, &task, visibility, &at)?;
                cleanup_status(&tx, channel_id, &task, visibility, &at)?
            }
        }
        _ => return Err(AuthError::InvalidPayload),
    };
    tx.commit().map_err(db_error)?;
    Ok(result)
}

fn cleanup_status(
    db: &Connection,
    channel: &str,
    task: &str,
    visibility: i64,
    at: &str,
) -> Result<Value, AuthError> {
    let mut statement = db
        .prepare(
            "WITH candidates(device_id) AS (
           SELECT m.device_id FROM channel_memberships m
             WHERE m.channel_id = ?1 AND m.visible_from_seq <= ?3
           UNION
           SELECT s.device_id FROM agent_sessions s
             WHERE s.channel_id = ?1 AND s.started_at <= ?4
           UNION
           SELECT r.device_id FROM shared_task_cleanup_receipts r
             WHERE r.channel_id = ?1 AND r.task_id = ?2
         )
         SELECT c.device_id, r.confirmed_at FROM candidates c
         LEFT JOIN shared_task_cleanup_receipts r
           ON r.device_id = c.device_id AND r.channel_id = ?1 AND r.task_id = ?2
         ORDER BY c.device_id LIMIT 101",
        )
        .map_err(db_error)?;
    let mut rows = statement
        .query(params![channel, task, visibility, at])
        .map_err(db_error)?;
    let mut devices = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        devices.push(json!({
            "device_id": row.get::<_, String>(0).map_err(db_error)?,
            "confirmed_at": row.get::<_, Option<String>>(1).map_err(db_error)?,
        }));
    }
    let has_more = devices.len() > 100;
    devices.truncate(100);
    Ok(json!({"task_id": task, "retired": true, "retired_at": at,
        "devices": devices, "has_more_devices": has_more, "device_scope": "possible_cached_copies"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_cleanup_lists_a_second_device_and_keeps_its_receipt() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE channel_memberships(channel_id, device_id, visible_from_seq);
             CREATE TABLE agent_sessions(channel_id, device_id, started_at);
             CREATE TABLE shared_task_cleanup_receipts(channel_id, task_id, device_id, confirmed_at);
             INSERT INTO channel_memberships VALUES ('channel', 'first', 1);
             INSERT INTO agent_sessions VALUES ('channel', 'first', '2026-01-01T00:00:00Z'),
                 ('channel', 'second', '2026-01-01T00:00:00Z'),
                 ('unrelated', 'unrelated', '2026-01-01T00:00:00Z'),
                 ('channel', 'later', '2026-01-03T00:00:00Z');
             INSERT INTO shared_task_cleanup_receipts
                 VALUES ('channel', 'task', 'second', '2026-01-02T01:00:00Z');",
        ).unwrap();
        let status = cleanup_status(&db, "channel", "task", 2, "2026-01-02T00:00:00Z").unwrap();
        assert_eq!(
            status["devices"],
            json!([
                {"device_id":"first","confirmed_at":null},
                {"device_id":"second","confirmed_at":"2026-01-02T01:00:00Z"},
            ])
        );
    }
}
