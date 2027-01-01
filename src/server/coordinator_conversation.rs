//! Project-scoped operator requests addressed to the coordinator function.

use super::{context::AuthContext, error::AuthError, events::rfc3339_utc, fleet, membership};
use crate::content_guard::Field;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::SystemTime;
use uuid::Uuid;

const PAGE: usize = 20;
const BODY_BYTES: usize = 8192;

fn db<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Send {
    operation_id: String,
    subject: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Agent {
    Inbox,
    Ack {
        conversation_request: String,
        operation_id: String,
        coordinator_revision: i64,
    },
    Reply {
        conversation_request: String,
        operation_id: String,
        body: String,
        coordinator_revision: i64,
    },
}

fn identifier(text: &str) -> Result<String, AuthError> {
    Uuid::parse_str(text)
        .map(|id| id.to_string())
        .map_err(|_| AuthError::InvalidPayload)
}

fn digest(data: &str) -> String {
    format!("{:x}", Sha256::digest(data.as_bytes()))
}

fn channel(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    write: bool,
) -> Result<String, AuthError> {
    let id: String = db(tx
        .query_row(
            "SELECT c.channel_id FROM channels c JOIN projects p ON c.project_id = p.project_id
         WHERE p.project_id = ?1 AND c.name = p.name",
            [project],
            |row| row.get(0),
        )
        .optional())?
    .ok_or(AuthError::NotFound)?;
    membership::require_channel_member_read(tx, context, &id)?;
    let scope =
        membership::resolve_channel(tx, &context.org.org_id, &id)?.ok_or(AuthError::NotFound)?;
    if scope.phase == "purging" {
        return Err(AuthError::NotFound);
    }
    if write && (scope.state != membership::ChannelState::Open || scope.phase != "open") {
        return Err(AuthError::ChannelNotOpen);
    }
    Ok(id)
}

fn operator(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    write: bool,
) -> Result<(String, String), AuthError> {
    membership::require_active_member(tx, context)?;
    membership::require_human_member(tx, context)?;
    let (project, admin) = fleet::project_access(tx, context, project)?;
    if !admin {
        return Err(AuthError::Forbidden);
    }
    let channel = channel(tx, context, &project, write)?;
    Ok((project, channel))
}

fn request_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "request_id":row.get::<_, String>(0)?,
        "subject":row.get::<_, String>(1)?,
        "body":row.get::<_, String>(2)?,
        "saved_at":row.get::<_, String>(3)?,
        "author":{"account_id":row.get::<_, String>(4)?, "name":row.get::<_, String>(5)?},
    }))
}

fn evidence(tx: &Transaction<'_>, request: &str, value: &mut Value) -> Result<(), AuthError> {
    let mut query = db(tx.prepare_cached(
        "SELECT kind, account_id, role, revision, body, created_at, account_name
           FROM fleet_coordinator_actions WHERE request_id = ?1",
    ))?;
    let rows = db(query.query_map([request], |row| {
        let kind: String = row.get(0)?;
        Ok((
            kind,
            json!({
                "author":{"account_id":row.get::<_, String>(1)?, "role":row.get::<_, String>(2)?, "name":row.get::<_, String>(6)?},
                "coordinator_revision":row.get::<_, i64>(3)?,
                "body":row.get::<_, String>(4)?,
                "recorded_at":row.get::<_, String>(5)?,
            }),
        ))
    }))?;
    for row in rows {
        let (kind, data) = db(row)?;
        value[kind] = data;
    }
    value["state"] = json!(if !value["reply"].is_null() {
        "replied"
    } else if !value["acknowledged"].is_null() {
        "acknowledged"
    } else {
        "saved"
    });
    Ok(())
}

fn item(tx: &Transaction<'_>, id: &str) -> Result<Value, AuthError> {
    let mut value = db(tx
        .query_row(
            "SELECT request_id, subject, body, created_at, operator_account_id, operator_name
         FROM fleet_coordinator_requests WHERE request_id = ?1 AND retired_at IS NULL",
            [id],
            request_row,
        )
        .optional())?
    .ok_or(AuthError::NotFound)?;
    evidence(tx, id, &mut value)?;
    Ok(value)
}

fn list(
    tx: &Transaction<'_>,
    project: &str,
    channel: &str,
    account: Option<&str>,
) -> Result<Value, AuthError> {
    let unfinished = if account.is_none() {
        "AND NOT EXISTS (SELECT 1 FROM fleet_coordinator_actions WHERE request_id = r.request_id AND kind = 'reply')"
    } else {
        ""
    };
    let direction = if account.is_some() { "DESC" } else { "ASC" };
    let mut query = db(tx.prepare_cached(&format!(
        "SELECT request_id, subject, body, created_at, operator_account_id, operator_name
         FROM fleet_coordinator_requests r
         WHERE project_id = ?1 AND channel_id = ?2 AND retired_at IS NULL
           AND (?3 IS NULL OR operator_account_id = ?3) {unfinished}
         ORDER BY created_at {direction}, request_id {direction} LIMIT ?4"
    )))?;
    let rows = db(query.query_map(
        params![project, channel, account, PAGE as i64 + 1],
        request_row,
    ))?;
    let mut items = db(rows.collect::<rusqlite::Result<Vec<_>>>())?;
    let has_more = items.len() > PAGE;
    items.truncate(PAGE);
    for record in &mut items {
        let id = record["request_id"]
            .as_str()
            .ok_or(AuthError::Internal)?
            .to_owned();
        evidence(tx, &id, record)?;
    }
    Ok(json!({"conversation_id":project,"requests":items,"has_more":has_more}))
}

pub(super) fn read(
    conn: &Connection,
    context: &AuthContext,
    project: &str,
) -> Result<Value, AuthError> {
    let tx = db(conn.unchecked_transaction())?;
    let (id, channel) = operator(&tx, context, project, false)?;
    list(&tx, &id, &channel, Some(&context.account_id))
}

pub(super) fn send(
    conn: &mut Connection,
    context: &AuthContext,
    project: &str,
    send: Send,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let operation = identifier(&send.operation_id)?;
    if send.subject.len() > crate::contract::SUBJECT_BYTES
        || send.body.len() > BODY_BYTES
        || send.body.trim().is_empty()
    {
        return Err(AuthError::InvalidPayload);
    }
    let tx = db(conn.transaction_with_behavior(TransactionBehavior::Immediate))?;
    let (project, channel) = operator(&tx, context, project, true)?;
    let policy = super::content_policy::channel_policy(&tx, &context.org.org_id, &channel)?;
    policy.scan(Field::Subject, &send.subject, None)?;
    policy.scan(Field::Body, &send.body, None)?;
    let digest = digest(&json!([send.subject, send.body]).to_string());
    let existing: Option<(String, String, Option<String>)> = db(tx
        .query_row(
            "SELECT request_id, request_digest, retired_at FROM fleet_coordinator_requests
          WHERE project_id = ?1 AND operator_account_id = ?2 AND operation_id = ?3",
            params![project, context.account_id, operation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional())?;
    if let Some((id, saved_digest, retired)) = existing {
        if retired.is_some() {
            return Err(AuthError::NotFound);
        }
        if saved_digest != digest {
            return Err(AuthError::OperationConflict);
        }
        return Ok(json!({"conversation_id":project,"request":item(&tx, &id)?,"replayed":true}));
    }
    let id = Uuid::new_v4().to_string();
    let actor = super::sessions::attribution_for(&tx, context, &channel)?;
    db(tx.execute(
        "INSERT INTO fleet_coordinator_requests
         (request_id, project_id, channel_id, operator_account_id, operator_name, operation_id,
          request_digest, subject, body, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            id,
            project,
            channel,
            context.account_id,
            actor.username.as_deref().unwrap_or(&actor.account_id),
            operation,
            digest,
            send.subject,
            send.body,
            rfc3339_utc(now),
        ],
    ))?;
    let request = item(&tx, &id)?;
    db(tx.commit())?;
    Ok(json!({"conversation_id":project,"request":request,"replayed":false}))
}

pub(super) struct Holder<'a> {
    pub role: &'a str,
    pub revision: i64,
}

pub(super) fn agent(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    holder: Holder<'_>,
    input: Agent,
    now: SystemTime,
) -> Result<Value, AuthError> {
    membership::require_human_member(tx, context)?;
    let channel = channel(tx, context, project, !matches!(input, Agent::Inbox))?;
    let (kind, request_id, operation_id, body, revision) = match input {
        Agent::Inbox => {
            let mut inbox = list(tx, project, &channel, None)?;
            inbox["coordinator_revision"] = json!(holder.revision);
            return Ok(inbox);
        }
        Agent::Ack {
            conversation_request,
            operation_id,
            coordinator_revision,
        } => (
            "acknowledged",
            conversation_request,
            operation_id,
            String::new(),
            coordinator_revision,
        ),
        Agent::Reply {
            conversation_request,
            operation_id,
            body,
            coordinator_revision,
        } => {
            if body.len() > BODY_BYTES || body.trim().is_empty() {
                return Err(AuthError::InvalidPayload);
            }
            let policy = super::content_policy::channel_policy(tx, &context.org.org_id, &channel)?;
            policy.scan(Field::Body, &body, None)?;
            (
                "reply",
                conversation_request,
                operation_id,
                body,
                coordinator_revision,
            )
        }
    };
    if revision != holder.revision {
        return Err(AuthError::CoordinatorSuperseded);
    }
    let id = identifier(&request_id)?;
    let operation = identifier(&operation_id)?;
    let in_scope: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM fleet_coordinator_requests
          WHERE request_id = ?1 AND project_id = ?2 AND channel_id = ?3 AND retired_at IS NULL)",
        params![id, project, channel],
        |row| row.get(0),
    ))?;
    if !in_scope {
        return Err(AuthError::NotFound);
    }
    let body_digest = digest(&body);
    let prior: Option<(String, String, String)> = db(tx
        .query_row(
            "SELECT operation_id, account_id, body_digest FROM fleet_coordinator_actions
          WHERE request_id = ?1 AND kind = ?2",
            params![id, kind],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional())?;
    if let Some((saved_id, saved_actor, saved_digest)) = prior {
        if kind == "reply"
            && (saved_id != operation
                || saved_actor != context.account_id
                || saved_digest != body_digest)
        {
            return Err(AuthError::OperationConflict);
        }
        return Ok(json!({"request":item(tx, &id)?,"replayed":true}));
    }
    if kind == "acknowledged" && !item(tx, &id)?["reply"].is_null() {
        return Err(AuthError::OperationConflict);
    }
    let actor = super::sessions::attribution_for(tx, context, &channel)?;
    db(tx.execute(
        "INSERT INTO fleet_coordinator_actions
         (request_id, kind, operation_id, account_id, device_id, role, revision, body, body_digest, created_at, account_name)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            id, kind, operation, context.account_id, context.device_id, holder.role,
            holder.revision, body, body_digest, rfc3339_utc(now),
            actor.username.as_deref().unwrap_or(&actor.account_id),
        ],
    ))?;
    Ok(json!({"request":item(tx, &id)?,"replayed":false}))
}

/// Apply the standing channel policy to completed requests and preserve replay tombstones.
/// A conversation with an unanswered request remains available for the successor.
pub(super) fn retire_completed(
    tx: &Transaction<'_>,
    channel: &str,
    cutoff: &str,
    stamp: &str,
    max_requests: i64,
    max_bytes: u64,
) -> Result<usize, AuthError> {
    if max_requests == 0 || max_bytes == 0 {
        return Ok(0);
    }
    let mut query = db(tx.prepare_cached(
        "SELECT r.request_id, length(CAST(r.subject AS BLOB)) + length(CAST(r.body AS BLOB))
                  + length(CAST(a.body AS BLOB))
         FROM fleet_coordinator_requests r JOIN fleet_coordinator_actions a
              ON a.request_id = r.request_id AND a.kind = 'reply'
         WHERE r.channel_id = ?1 AND r.retired_at IS NULL AND r.created_at < ?2 AND a.created_at < ?2
         ORDER BY r.created_at, r.request_id LIMIT ?3",
    ))?;
    let rows = db(
        query.query_map(params![channel, cutoff, max_requests], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        }),
    )?;
    let mut remaining = max_bytes;
    let mut count = 0;
    for row in rows {
        let (id, bytes) = db(row)?;
        let Some(bytes_left) = remaining.checked_sub(bytes as u64) else {
            break;
        };
        remaining = bytes_left;
        db(tx.execute(
            "UPDATE fleet_coordinator_requests SET subject = '', body = '', request_digest = '', retired_at = ?2
             WHERE request_id = ?1",
            params![id, stamp],
        ))?;
        db(tx.execute(
            "UPDATE fleet_coordinator_actions SET body = '', body_digest = '' WHERE request_id = ?1",
            [&id],
        ))?;
        count += 1;
    }
    Ok(count)
}
