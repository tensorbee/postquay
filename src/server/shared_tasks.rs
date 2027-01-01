//! Authenticated server storage for the versioned task-memory feed.
use crate::server::{
    context::AuthContext,
    error::AuthError,
    events::rfc3339_utc,
    membership::{self, ChannelRow, ChannelState},
    sessions,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::SystemTime;
use uuid::Uuid;

pub const CAPABILITY: &str = "task_memory_v1";
pub const CACHE_ANCHOR_CAPABILITY: &str = "task_memory_cache_anchor_v1";
const MAX_RECORDS: usize = 16;
const FEED_BYTES: usize = 60 * 1024;
const RECORD_WIRE_BYTES: usize = 56 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub(super) source_event_id: String,
    pub(super) kind: String,
    title: Option<String>,
    text: String,
    source_agent: Option<String>,
    commit: Option<String>,
    dirty: Option<bool>,
    #[serde(default)]
    references: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publish {
    pub restore_epoch: Option<String>,
    pub operation_id: String,
    pub session_id: String,
    pub generation: i64,
    pub task_id: String,
    pub records: Vec<Record>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub session_id: String,
    pub anchor_order: Option<i64>,
    pub anchor_event_id: Option<String>,
    pub task_id: Option<String>,
    pub after: Option<i64>,
    #[serde(default)]
    pub include_conflicts: bool,
}

pub(super) struct Actor {
    pub(super) agent_id: String,
    pub(super) visible_from_seq: i64,
    last_seen: String,
    active: bool,
}

fn db_error(_: rusqlite::Error) -> AuthError {
    AuthError::Internal
}

pub(super) fn uuid(value: &str) -> Result<String, AuthError> {
    Uuid::parse_str(value)
        .map(|id| id.to_string())
        .map_err(|_| AuthError::InvalidPayload)
}

pub(super) fn actor(
    db: &Connection,
    context: &AuthContext,
    channel_id: &str,
    session_id: &str,
) -> Result<Actor, AuthError> {
    db.query_row(
        "SELECT s.agent_id, m.visible_from_seq, s.last_seen, s.ended_at IS NULL
         FROM agent_sessions s
         JOIN channel_agents a
           ON a.channel_id = s.channel_id AND a.agent_id = s.agent_id AND a.account_id = s.account_id
         JOIN channel_memberships m
           ON m.channel_id = s.channel_id AND m.agent_id = s.agent_id AND m.account_id = s.account_id
         WHERE s.channel_id = ?1 AND s.session_id = ?2 AND s.org_id = ?3
           AND s.account_id = ?4 AND s.device_id = ?5 AND s.revoked_at IS NULL
           AND a.state = 'active' AND m.state = 'active'",
        params![channel_id, session_id, context.org.org_id, context.account_id, context.device_id],
        |row| Ok(Actor {
            agent_id: row.get(0)?, visible_from_seq: row.get(1)?,
            last_seen: row.get(2)?, active: row.get(3)?,
        }),
    ).optional().map_err(db_error)?.ok_or(AuthError::NotFound)
}

pub(super) fn live(actor: &Actor, now: SystemTime) -> Result<(), AuthError> {
    if !actor.active {
        return Err(AuthError::SessionClosed);
    }
    sessions::require_heard(now, &actor.last_seen)
}

pub(super) fn channel(
    db: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<ChannelRow, AuthError> {
    let channel = membership::resolve_channel_any(db, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.phase == "purging" {
        return Err(AuthError::NotFound);
    }
    Ok(channel)
}

fn valid_reference(value: &str) -> bool {
    value.len() <= 1024
        && !value.contains(['\\', ':'])
        && !value.chars().any(char::is_control)
        && value
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

pub(super) fn encode_record(mut record: Record) -> Result<(Record, String), AuthError> {
    record.source_event_id = uuid(&record.source_event_id)?;
    if record.text.trim().is_empty()
        || record
            .source_agent
            .as_ref()
            .is_some_and(|label| sessions::label_is_invalid(label, 96))
        || record.commit.as_ref().is_some_and(|commit| {
            !(commit.len() == 40 || commit.len() == 64)
                || !commit.bytes().all(|b| b.is_ascii_hexdigit())
        })
        || record.references.len() > 16
        || !record.references.iter().all(|path| valid_reference(path))
    {
        return Err(AuthError::InvalidPayload);
    }
    let length = record.text.len()
        + record.title.as_ref().map_or(0, String::len)
        + record.references.iter().map(String::len).sum::<usize>();
    if length > crate::task_memory::MAX_BYTES {
        return Err(AuthError::InvalidPayload);
    }
    if record.kind == "brief" {
        if record.title.as_ref().is_none_or(|title| {
            title.trim().is_empty() || title.len() > 256 || title.chars().any(char::is_control)
        }) {
            return Err(AuthError::InvalidPayload);
        }
    } else if record.title.is_some()
        || !matches!(
            record.kind.as_str(),
            "decision" | "progress" | "blocker" | "check"
        )
    {
        return Err(AuthError::InvalidPayload);
    }
    let body = serde_json::to_string(&record).map_err(|_| AuthError::InvalidPayload)?;
    if body.len() > RECORD_WIRE_BYTES {
        return Err(AuthError::InvalidPayload);
    }
    Ok((record, body))
}

fn encode_records(records: Vec<Record>) -> Result<Vec<(Record, String)>, AuthError> {
    if records.is_empty() || records.len() > MAX_RECORDS {
        return Err(AuthError::InvalidPayload);
    }
    let mut identities = std::collections::HashSet::new();
    records
        .into_iter()
        .enumerate()
        .map(|(index, record)| {
            let (record, body) = encode_record(record)?;
            if (index == 0) != (record.kind == "brief")
                || !identities.insert(record.source_event_id.clone())
            {
                return Err(AuthError::InvalidPayload);
            }
            Ok((record, body))
        })
        .collect()
}

pub fn publish(
    connection: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    input: Publish,
    restore_epoch: Uuid,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let operation = uuid(&input.operation_id)?;
    let task_id = uuid(&input.task_id)?;
    let session_id = uuid(&input.session_id)?;
    if input.generation < 1 {
        return Err(AuthError::InvalidPayload);
    }
    let records = encode_records(input.records)?;
    let mut digest = Sha256::new();
    digest.update(task_id.as_bytes());
    digest.update(input.generation.to_be_bytes());
    for (_, body) in &records {
        digest.update((body.len() as u64).to_be_bytes());
        digest.update(body);
    }
    let digest = format!("{:x}", digest.finalize());
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    membership::require_active_member(&tx, context)?;
    membership::require_human_member(&tx, context)?;
    let channel = channel(&tx, context, channel_id)?;
    let actor = actor(&tx, context, &channel.channel_id, &session_id)?;
    if let Some(expected) = &input.restore_epoch {
        let expected = Uuid::parse_str(expected).map_err(|_| AuthError::InvalidPayload)?;
        if expected != restore_epoch {
            return Err(AuthError::ServerRegression);
        }
    }
    if let Some((visibility, _)) =
        super::shared_task_retention::retired(&tx, &channel.channel_id, &task_id)?
    {
        return Err(if visibility >= actor.visible_from_seq {
            AuthError::ContentUnavailable
        } else {
            AuthError::NotFound
        });
    }
    // Receipt reconciliation cannot expose earlier history to a rejoined agent.
    if let Some((previous, first, last, at)) = tx.query_row(
        "SELECT payload_digest, first_order, last_order, recorded_at
         FROM shared_task_receipts
         WHERE channel_id = ?1 AND operation_id = ?2 AND account_id = ?3 AND device_id = ?4 AND agent_id = ?5
           AND visibility_seq >= ?6",
        params![channel.channel_id, operation, context.account_id, context.device_id,
                actor.agent_id, actor.visible_from_seq],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, row.get::<_, String>(3)?)),
    ).optional().map_err(db_error)? {
        if previous != digest {
            return Err(AuthError::OperationConflict);
        }
        return Ok(json!({
            "task_id": task_id, "operation_id": operation, "first_order": first,
            "last_order": last, "recorded_at": at, "generation": input.generation,
        }));
    }
    if channel.state != ChannelState::Open || channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    if channel.generation != input.generation {
        return Err(AuthError::StaleGeneration);
    }
    live(&actor, now)?;
    let used = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM shared_tasks WHERE channel_id = ?1 AND task_id = ?2)
             OR EXISTS(SELECT 1 FROM shared_task_receipts WHERE channel_id = ?1 AND operation_id = ?3)",
        params![channel.channel_id, task_id, operation],
        |row| row.get::<_, bool>(0),
    ).map_err(db_error)?;
    if used {
        return Err(AuthError::OperationConflict);
    }
    let attribution =
        sessions::attribution_as(&tx, context, &channel.channel_id, Some(&actor.agent_id))?;
    let author = json!({
        "account_id": attribution.account_id, "device_id": attribution.device_id,
        "agent_id": actor.agent_id, "agent": attribution.agent_name, "session_id": session_id,
    })
    .to_string();
    let at = rfc3339_utc(now);
    tx.execute(
        "INSERT INTO shared_tasks (channel_id, task_id) VALUES (?1, ?2)",
        params![channel.channel_id, task_id],
    )
    .map_err(db_error)?;
    let mut first = 0;
    let mut last = 0;
    // A join appends its ordered membership event in the transaction that
    // assigns visible_from_seq. Sampling head under this writer gives a
    // visibility boundary without adding unfamiliar events to the old feed.
    for (record, body) in records {
        tx.execute(
            "INSERT INTO shared_task_events (channel_id, task_id, source_event_id, visibility_seq,
                 generation, kind, record_json, author_json, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                channel.channel_id,
                task_id,
                record.source_event_id,
                channel.head_seq,
                input.generation,
                record.kind,
                body,
                author,
                at
            ],
        )
        .map_err(db_error)?;
        last = tx.last_insert_rowid();
        if first == 0 {
            first = last;
        }
    }
    tx.execute(
        "INSERT INTO shared_task_receipts (channel_id, task_id, operation_id, account_id, device_id, agent_id,
              payload_digest, first_order, last_order, visibility_seq, generation, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![channel.channel_id, task_id, operation, context.account_id, context.device_id, actor.agent_id,
                digest, first, last, channel.head_seq, input.generation, at],
    ).map_err(db_error)?;
    super::project_broker::enqueue_notice(
        &tx,
        context,
        super::project_broker::Notice {
            channel: &channel.channel_id,
            original_agent: &actor.agent_id,
            reviewer: None,
            id: &operation,
            body: "An agent published a task update to the project.",
            source: json!({"kind":"task","task_id":task_id,"event_order": last, "original_agent_id": actor.agent_id}),
            visibility: channel.head_seq,
        },
        now,
    )?;
    tx.commit().map_err(db_error)?;
    Ok(json!({
        "task_id": task_id, "operation_id": operation, "first_order": first,
        "last_order": last, "recorded_at": at, "generation": input.generation,
    }))
}

pub fn page(
    db: &Connection,
    context: &AuthContext,
    channel_id: &str,
    query: Query,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let session = uuid(&query.session_id)?;
    let tx = db.unchecked_transaction().map_err(db_error)?;
    membership::require_active_member(&tx, context)?;
    let channel = channel(&tx, context, channel_id)?;
    let actor = actor(&tx, context, &channel.channel_id, &session)?;
    live(&actor, now)?;
    read_visible_page(
        &tx,
        &channel.channel_id,
        channel.generation,
        actor.visible_from_seq,
        PageOptions {
            task_id: query.task_id,
            after: query.after,
            anchor_order: query.anchor_order,
            anchor_event_id: query.anchor_event_id,
            include_conflicts: query.include_conflicts,
        },
        now,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WebQuery {
    pub task_id: Option<String>,
    pub after: Option<i64>,
}

pub(crate) fn web_page(
    db: &Connection,
    context: &AuthContext,
    channel_id: &str,
    query: WebQuery,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let tx = db.unchecked_transaction().map_err(db_error)?;
    membership::require_human_member(&tx, context)?;
    let channel = membership::channel_detail(&tx, context, channel_id)?;
    if channel.phase == "purging" {
        return Err(AuthError::NotFound);
    }
    read_visible_page(
        &tx,
        &channel.channel_id,
        channel.generation,
        channel.visible_from_seq,
        PageOptions {
            task_id: query.task_id,
            after: query.after,
            anchor_order: None,
            anchor_event_id: None,
            include_conflicts: false,
        },
        now,
    )
}

struct PageOptions {
    task_id: Option<String>,
    after: Option<i64>,
    anchor_order: Option<i64>,
    anchor_event_id: Option<String>,
    include_conflicts: bool,
}

fn read_visible_page(
    tx: &Connection,
    channel_id: &str,
    generation: i64,
    visible_from: i64,
    query: PageOptions,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let after = query.after.unwrap_or(0);
    if after < 0 {
        return Err(AuthError::InvalidPayload);
    }
    let task = query.task_id.as_deref().map(uuid).transpose()?;
    if let Some(task) = task.as_deref()
        && let Some((visibility, at)) = super::shared_task_retention::retired(tx, channel_id, task)?
    {
        if visibility < visible_from || !query.include_conflicts {
            return Err(AuthError::NotFound);
        }
        return Ok(json!({
            "version": 1, "task_id": task, "retired_at": at, "events": [],
            "generation": generation, "visible_from_seq": visible_from,
            "confirmed_at": rfc3339_utc(now), "next_after": after, "has_more": false,
        }));
    }
    let visible_head = task
        .as_deref()
        .map(|task| {
            tx.query_row(
                "SELECT event_order, source_event_id FROM shared_task_events
                 WHERE channel_id = ?1 AND task_id = ?2 AND visibility_seq >= ?3
                   AND record_json <> '{}'
                 ORDER BY event_order DESC LIMIT 1",
                params![channel_id, task, visible_from],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(db_error)
        })
        .transpose()?
        .flatten();
    if task.is_some() && visible_head.is_none() {
        return Err(AuthError::NotFound);
    }
    match (
        query.anchor_order,
        query.anchor_event_id.as_deref(),
        task.as_deref(),
    ) {
        (None, None, _) => {}
        (Some(order), Some(id), Some(task)) if order > 0 && query.include_conflicts => {
            let id = uuid(id)?;
            let same: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM shared_task_events
                 WHERE channel_id = ?1 AND task_id = ?2 AND event_order = ?3 AND source_event_id = ?4
                  AND visibility_seq >= ?5 AND record_json <> '{}')",
                params![channel_id, task, order, id, visible_from], |row| row.get(0),
            ).map_err(db_error)?;
            if !same {
                return Err(AuthError::ServerRegression);
            }
        }
        _ => return Err(AuthError::InvalidPayload),
    }
    let brief = if query.include_conflicts {
        task.as_deref()
            .map(|task| {
                tx.query_row(
                    "SELECT event_order, COALESCE(brief_revision, 1), record_json
                 FROM shared_task_events
                 WHERE channel_id = ?1 AND task_id = ?2 AND visibility_seq >= ?3
                   AND kind = 'brief' AND (brief_applied IS NULL OR brief_applied = 1)
                 ORDER BY event_order DESC LIMIT 1",
                    params![channel_id, task, visible_from],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_error)
                .and_then(|row| {
                    row.map(|(order, revision, body)| {
                        let record: Value =
                            serde_json::from_str(&body).map_err(|_| AuthError::Internal)?;
                        Ok(json!({"order": order, "revision": revision,
                        "title": record["title"], "goal": record["text"]}))
                    })
                    .transpose()
                })
            })
            .transpose()?
            .flatten()
    } else {
        None
    };
    // A selected task uses the channel/task/order index. A nullable OR
    // would instead walk the channel feed and filter unrelated tasks.
    let task_scope = if task.is_some() {
        "INDEXED BY shared_task_visible_history WHERE task_id = ?4"
    } else {
        "INDEXED BY shared_task_feed WHERE ?4 IS NULL"
    };
    let mut stmt = tx.prepare_cached(&format!(
        "SELECT event_order, task_id, generation, record_json, author_json, recorded_at, brief_applied, brief_revision
         FROM shared_task_events {task_scope}
         AND channel_id = ?1 AND event_order > ?2 AND visibility_seq >= ?3
         AND (?5 OR brief_applied IS NULL OR brief_applied = 1) AND record_json <> '{{}}'
         ORDER BY event_order LIMIT ?6",
    )).map_err(db_error)?;
    let mut rows = stmt
        .query(params![
            channel_id,
            after,
            visible_from,
            task,
            query.include_conflicts,
            MAX_RECORDS as i64 + 1
        ])
        .map_err(db_error)?;
    let mut used = 0;
    let mut events = Vec::new();
    let mut cursor = after;
    let mut more = false;
    while let Some(row) = rows.next().map_err(db_error)? {
        let order: i64 = row.get(0).map_err(db_error)?;
        let record: String = row.get(3).map_err(db_error)?;
        let author: String = row.get(4).map_err(db_error)?;
        let event = json!({
            "order": order, "task_id": row.get::<_, String>(1).map_err(db_error)?,
            "generation": row.get::<_, i64>(2).map_err(db_error)?,
            "record": serde_json::from_str::<Value>(&record).map_err(|_| AuthError::Internal)?,
            "author": serde_json::from_str::<Value>(&author).map_err(|_| AuthError::Internal)?,
            "recorded_at": row.get::<_, String>(5).map_err(db_error)?,
            "brief_applied": row.get::<_, Option<bool>>(6).map_err(db_error)?,
            "brief_revision": row.get::<_, Option<i64>>(7).map_err(db_error)?,
        });
        let size = event.to_string().len() + 1;
        if events.len() >= MAX_RECORDS || used + size > FEED_BYTES {
            if events.is_empty() {
                return Err(AuthError::Internal);
            }
            more = true;
            break;
        }
        events.push(event);
        cursor = order;
        used += size;
    }
    let mut page = json!({"version": 1, "events": events, "next_after": cursor, "has_more": more,
        "generation": generation, "visible_from_seq": visible_from,
        "confirmed_at": rfc3339_utc(now)});
    if query.include_conflicts {
        page["task_id"] = json!(task);
        if let Some((order, event_id)) = visible_head {
            page["visible_head"] = json!({"order": order, "event_id": event_id});
        }
        if let Some(task) = &task {
            page["archived"] = json!(
                tx.query_row(
                    "SELECT archived FROM shared_tasks WHERE channel_id = ?1 AND task_id = ?2",
                    params![channel_id, task],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(db_error)?
            );
        }
        page["brief"] = json!(brief);
    }
    Ok(page)
}
