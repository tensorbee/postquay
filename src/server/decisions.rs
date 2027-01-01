//! Tenant-scoped decision history and source-thread visibility.
use super::{AppState, context::AuthContext, error::AuthError, events::rfc3339_utc, fleet};
use crate::content_guard::Field;
use axum::{
    Json,
    extract::{Extension, Path, State, rejection::JsonRejection},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::SystemTime;
use uuid::Uuid;

const MAX_PAGE: usize = 20;
const MAX_DECISION: usize = 4096;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Channel,
    Project,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    List {
        #[serde(default)]
        active: bool,
        #[serde(default)]
        after: i64,
    },
    Pin {
        operation_id: String,
        decision: String,
        source_thread: Option<String>,
    },
    Supersede {
        operation_id: String,
        decision: String,
        predecessor: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    session_id: String,
    scope: Scope,
    fence: Option<fleet::Fence>,
    input: Action,
}

fn db<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

struct Access<'a> {
    project: String,
    channel: &'a str,
    scope_channel: Option<&'a str>,
    account: &'a str,
    org: &'a str,
    author: String,
}

// A private source is visible only while the caller can read retained content
// in its channel. Both listings and predecessor lookup use this boundary.
const VISIBLE: &str = "
    (d.source_thread_id IS NULL OR EXISTS (
        SELECT 1 FROM channel_memberships m
        JOIN channels c ON c.channel_id = m.channel_id
        JOIN messages msg ON msg.channel_id = c.channel_id
          AND msg.message_id = d.source_thread_id AND msg.parent_id IS NULL
        JOIN message_receipts r ON r.channel_id = msg.channel_id AND r.message_id = msg.message_id
        WHERE c.channel_id = d.source_channel_id AND c.org_id = ?4
          AND c.project_id = d.project_id AND m.account_id = ?3
          AND m.state = 'active' AND r.seq >= m.visible_from_seq
          AND NOT EXISTS(SELECT 1 FROM channel_lifecycle l WHERE l.channel_id = c.channel_id AND l.phase = 'purging')
          AND NOT EXISTS(SELECT 1 FROM message_retirements retired
              WHERE retired.channel_id = msg.channel_id AND retired.message_id = msg.message_id)
    ))";

fn list(
    conn: &Connection,
    access: &Access<'_>,
    active: bool,
    after: i64,
) -> Result<Value, AuthError> {
    if after < 0 {
        return Err(AuthError::InvalidPayload);
    }
    let mut stmt = db(conn.prepare(&format!(
        "SELECT d.seq, d.decision_id, d.decision, d.author_label, d.author_account_id,
                d.created_at, d.predecessor_id, d.source_channel_id, d.source_thread_id,
                NOT EXISTS(SELECT 1 FROM pinned_decisions s WHERE s.predecessor_id = d.decision_id) AS active
         FROM pinned_decisions d WHERE d.project_id = ?1 AND d.channel_id IS ?2
           AND {VISIBLE} AND d.seq > ?5 AND (?6 = 0 OR active)
         ORDER BY d.seq LIMIT ?7"
    )))?;
    let rows = db(stmt.query_map(
        params![access.project, access.scope_channel, access.account, access.org, after, active, MAX_PAGE as i64 + 1],
        |row| {
            let source: Option<String> = row.get(8)?;
            let source_channel: Option<String> = row.get(7)?;
            Ok(json!({
                "seq": row.get::<_, i64>(0)?,
                "decision_id": row.get::<_, String>(1)?,
                "decision": row.get::<_, String>(2)?,
                "author": {"label": row.get::<_, String>(3)?, "account_id": row.get::<_, String>(4)?},
                "created_at": row.get::<_, String>(5)?,
                "predecessor": row.get::<_, Option<String>>(6)?,
                "source": source.map(|id| json!({"thread_id": id, "channel_id": source_channel})),
                "active": row.get::<_, bool>(9)?,
            }))
        },
    ))?;
    let mut rows = db(rows.collect::<rusqlite::Result<Vec<_>>>())?;
    let has_more = rows.len() > MAX_PAGE;
    rows.truncate(MAX_PAGE);
    let next = rows
        .last()
        .and_then(|row| row["seq"].as_i64())
        .unwrap_or(after);
    Ok(json!({"decisions": rows, "has_more": has_more, "next": next}))
}

pub(super) fn briefing(
    conn: &Connection,
    context: &AuthContext,
    project: &str,
    channel: &str,
) -> Result<Value, AuthError> {
    let mut access = Access {
        project: project.to_owned(),
        channel,
        scope_channel: None,
        account: &context.account_id,
        org: &context.org.org_id,
        author: String::new(),
    };
    let project_decisions = list(conn, &access, true, 0)?;
    access.scope_channel = Some(channel);
    let channel_decisions = list(conn, &access, true, 0)?;
    Ok(json!({
        "project": project_decisions["decisions"],
        "channel": channel_decisions["decisions"],
        "has_more": project_decisions["has_more"] == true || channel_decisions["has_more"] == true,
    }))
}

fn source_visible(conn: &Connection, access: &Access<'_>, thread: &str) -> Result<bool, AuthError> {
    db(conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM channel_memberships m
            JOIN messages msg ON msg.channel_id = m.channel_id AND msg.message_id = ?3
              AND msg.parent_id IS NULL
            JOIN message_receipts r ON r.channel_id = msg.channel_id AND r.message_id = msg.message_id
            WHERE m.channel_id = ?1 AND m.account_id = ?2 AND m.state = 'active'
              AND r.seq >= m.visible_from_seq
         )",
        params![access.channel, access.account, thread],
        |row| row.get(0),
    ))
}

fn mutate(
    conn: &Connection,
    access: &Access<'_>,
    action: Action,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let source_channel = matches!(
        &action,
        Action::Pin {
            source_thread: Some(_),
            ..
        }
    )
    .then_some(access.channel);
    let bytes = serde_json::to_vec(&(access.scope_channel, source_channel, &action))
        .map_err(|_| AuthError::Internal)?;
    let digest = format!("{:x}", Sha256::digest(bytes));
    let (operation, text, source, predecessor) = match action {
        Action::Pin {
            operation_id,
            decision,
            source_thread,
        } => (operation_id, decision, source_thread, None),
        Action::Supersede {
            operation_id,
            decision,
            predecessor,
        } => (operation_id, decision, None, Some(predecessor)),
        Action::List { .. } => return Err(AuthError::InvalidPayload),
    };
    let operation = super::shared_tasks::uuid(&operation)?;
    if text.trim().is_empty() || text.len() > MAX_DECISION {
        return Err(AuthError::InvalidPayload);
    }
    let policy = super::content_policy::channel_policy(conn, access.org, access.channel)?;
    policy.scan(Field::Decision, &text, None)?;
    let replay: Option<(String, String)> = db(conn
        .query_row(
            "SELECT decision_id, request_digest FROM pinned_decisions
          WHERE project_id = ?1 AND author_account_id = ?2 AND operation_id = ?3",
            params![access.project, access.account, operation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?;
    if let Some((id, recorded)) = replay {
        if recorded != digest {
            return Err(AuthError::OperationConflict);
        }
        return Ok(json!({"decision_id": id, "replayed": true}));
    }

    let predecessor = predecessor
        .map(|id| super::shared_tasks::uuid(&id))
        .transpose()?;
    let (source_channel, source_thread) = if let Some(id) = &predecessor {
        let state: Option<(Option<String>, Option<String>, bool)> = db(conn.query_row(
            &format!(
                "SELECT d.source_channel_id, d.source_thread_id,
                        EXISTS(SELECT 1 FROM pinned_decisions s WHERE s.predecessor_id = d.decision_id)
                 FROM pinned_decisions d WHERE d.project_id = ?1 AND d.channel_id IS ?2
                   AND {VISIBLE} AND d.decision_id = ?5"
            ),
            params![access.project, access.scope_channel, access.account, access.org, id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional())?;
        let (channel, thread, replaced) = state.ok_or(AuthError::NotFound)?;
        if replaced {
            return Err(AuthError::StaleRevision);
        }
        (channel, thread)
    } else if let Some(thread) = source {
        let thread = super::shared_tasks::uuid(&thread)?;
        if !source_visible(conn, access, &thread)? {
            return Err(AuthError::NotFound);
        }
        (Some(access.channel.to_owned()), Some(thread))
    } else {
        (None, None)
    };
    let id = Uuid::new_v4().to_string();
    db(conn.execute(
        "INSERT INTO pinned_decisions (
            decision_id, project_id, channel_id, source_channel_id, source_thread_id, predecessor_id,
            author_account_id, author_label, created_at, decision, operation_id, request_digest)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![id, access.project, access.scope_channel, source_channel, source_thread, predecessor,
                access.account, access.author, rfc3339_utc(now), text, operation, digest],
    ))?;
    Ok(json!({"decision_id": id, "replayed": false}))
}

fn run(
    conn: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    request: Request,
    now: SystemTime,
    restore: Uuid,
) -> Result<Value, AuthError> {
    let tx = db(conn.transaction_with_behavior(TransactionBehavior::Immediate))?;
    super::membership::require_active_member(&tx, context)?;
    let channel = super::shared_tasks::channel(&tx, context, channel_id)?;
    let session_id = super::shared_tasks::uuid(&request.session_id)?;
    let actor = super::shared_tasks::actor(&tx, context, &channel.channel_id, &session_id)?;
    super::shared_tasks::live(&actor, now)?;
    fleet::require_project_channel_access(&tx, &channel.channel_id, &context.account_id)?;
    let project: String = db(tx.query_row(
        "SELECT project_id FROM channels WHERE channel_id = ?1 AND org_id = ?2",
        params![channel.channel_id, context.org.org_id],
        |row| row.get(0),
    ))?;
    let (scope_channel, author) = match (request.scope, request.fence) {
        (Scope::Project, Some(fence)) => {
            fleet::validate_fence(&tx, context, &project, &fence, restore)?;
            (None, fence.role)
        }
        (Scope::Channel, None) => {
            let label = super::sessions::attribution_as(
                &tx,
                context,
                &channel.channel_id,
                Some(&actor.agent_id),
            )?
            .agent_name
            .ok_or(AuthError::NotFound)?;
            (Some(channel.channel_id.as_str()), label)
        }
        _ => return Err(AuthError::InvalidPayload),
    };
    let access = Access {
        project,
        channel: &channel.channel_id,
        scope_channel,
        account: &context.account_id,
        org: &context.org.org_id,
        author,
    };
    let result = match request.input {
        Action::List { active, after } => list(&tx, &access, active, after)?,
        action => {
            if channel.state != super::membership::ChannelState::Open || channel.phase != "open" {
                return Err(AuthError::ChannelNotOpen);
            }
            mutate(&tx, &access, action, now)?
        }
    };
    db(tx.commit())?;
    Ok(result)
}

pub(crate) async fn command(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel): Path<String>,
    payload: Result<Json<Request>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return AuthError::InvalidPayload.into_response();
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let restore = state.restore_epoch;
    match runtime
        .writer
        .run(move |conn, now| run(conn, &context, &channel, request, now, restore))
        .await
    {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => super::http::writer_error_response(error),
    }
}
