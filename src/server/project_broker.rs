//! Durable routing between fleet roles through the current coordinator.

use super::{context::AuthContext, error::AuthError, events::rfc3339_utc, membership};
use crate::content_guard::Field;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::SystemTime;
use uuid::Uuid;

const BODY_BYTES: usize = 8192;

fn db<T>(value: rusqlite::Result<T>) -> Result<T, AuthError> {
    value.map_err(|_| AuthError::Internal)
}

pub(super) fn project(conn: &Connection, channel: &str) -> Result<Option<String>, AuthError> {
    db(conn
        .query_row(
            "SELECT p.project_id FROM channels c JOIN projects p ON p.project_id = c.project_id
         WHERE c.channel_id = ?1 AND p.kind = 'fleet'",
            [channel],
            |row| row.get(0),
        )
        .optional())
}

pub(super) fn direct(
    tx: &Transaction<'_>,
    context: &AuthContext,
    channel: &str,
    sender: &str,
    recipient: Option<&str>,
    now: SystemTime,
) -> Result<(), AuthError> {
    let Some(project) = project(tx, channel)? else {
        return Ok(());
    };
    let recipient = recipient.ok_or(AuthError::CoordinatorRequired)?;
    let coordinator = super::fleet::routing_coordinator(tx, &project, now)?
        .ok_or(AuthError::CoordinatorRequired)?;
    let owns: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM role_leases WHERE project_id = ?1
           AND mailbox_agent_id = ?2 AND account_id = ?3 AND device_id = ?4 AND status = 'active')",
        params![project, sender, context.account_id, context.device_id],
        |row| row.get(0),
    ))?;
    let peer: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM role_leases WHERE project_id = ?1
           AND mailbox_agent_id = ?2 AND status IN ('active','offline'))",
        params![project, recipient],
        |row| row.get(0),
    ))?;
    let coordinates = coordinator.mailbox == sender
        && coordinator.account == context.account_id
        && coordinator.device == context.device_id;
    if owns && peer && (coordinates || coordinator.mailbox == recipient) {
        return Ok(());
    }
    Err(AuthError::CoordinatorRequired)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Inbox,
    Ask {
        operation_id: String,
        body: String,
        role: Option<String>,
    },
    Forward {
        broker_id: String,
        operation_id: String,
        role: String,
        coordinator_revision: i64,
        body: String,
    },
    Answer {
        broker_id: String,
        operation_id: String,
        body: String,
    },
    Relay {
        broker_id: String,
        operation_id: String,
        coordinator_revision: i64,
        body: String,
    },
}

pub(super) struct Scope<'a> {
    pub project: &'a str,
    pub channel: &'a str,
    pub role: &'a str,
    pub coordinator_revision: Option<i64>,
    pub visible_from: i64,
}

struct Request {
    id: String,
    role: Option<String>,
    account: String,
    name: String,
    requested: Option<String>,
    body: String,
    source: String,
    saved: String,
}

impl Request {
    fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            role: row.get(1)?,
            account: row.get(2)?,
            name: row.get(3)?,
            requested: row.get(4)?,
            body: row.get(5)?,
            source: row.get(6)?,
            saved: row.get(7)?,
        })
    }
}

const REQUEST: &str = "SELECT request_id, requester_role, requester_account, requester_name,
                       requested_role, body, source_json, created_at FROM fleet_broker_requests";

fn evidence(tx: &Transaction<'_>, request: &Request) -> Result<Value, AuthError> {
    let mut result = json!({
        "broker_id":request.id, "requester":{"role":request.role,"account_id":request.account,"name":request.name},
        "body":request.body,"requested_role":request.requested,
        "source":serde_json::from_str::<Value>(&request.source).map_err(|_| AuthError::Internal)?,
        "saved_at":request.saved,
    });
    let mut query = db(tx.prepare_cached(
        "SELECT action, actor_role, actor_account, actor_name, coordinator_revision,
                target_role, body, created_at FROM fleet_broker_steps WHERE request_id = ?1",
    ))?;
    let rows = db(query.query_map([&request.id], |row| {
        Ok((row.get::<_, String>(0)?, json!({
            "author":{"role":row.get::<_, String>(1)?, "account_id":row.get::<_, String>(2)?, "name":row.get::<_, String>(3)?},
            "coordinator_revision":row.get::<_, Option<i64>>(4)?,
            "target_role":row.get::<_, Option<String>>(5)?, "body":row.get::<_, String>(6)?,
            "recorded_at":row.get::<_, String>(7)?,
        })))
    }))?;
    for row in rows {
        let (action, data) = db(row)?;
        result[action] = data;
    }
    Ok(result)
}

fn permitted_view(scope: &Scope<'_>, request: &Request, mut value: Value) -> Value {
    if scope.coordinator_revision.is_some() {
        return value;
    }
    if request.role.as_deref() == Some(scope.role) {
        if !value["relay"].is_null() {
            value["answer_author"] = value["answer"]["author"].clone();
        }
        value
            .as_object_mut()
            .expect("broker request object")
            .remove("answer");
        value
            .as_object_mut()
            .expect("broker request object")
            .remove("forward");
        return value;
    }
    json!({
        "broker_id":request.id,"requester":value["requester"],"source":value["source"],
        "forward":value["forward"],"answer":value["answer"],
    })
}

fn role_exists(tx: &Transaction<'_>, project: &str, role: &str) -> Result<bool, AuthError> {
    db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM role_leases l JOIN projects p USING(project_id)
          JOIN org_memberships o ON o.account_id = l.account_id AND o.org_id = p.org_id
          WHERE l.project_id = ?1 AND l.role_name = ?2
           AND l.status IN ('active','offline') AND l.mailbox_agent_id IS NOT NULL AND o.state = 'active')",
        params![project, role], |row| row.get(0),
    ))
}

fn request_by_id(tx: &Transaction<'_>, scope: &Scope<'_>, id: &str) -> Result<Request, AuthError> {
    db(tx
        .query_row(
            &format!(
                "{REQUEST} WHERE project_id = ?1 AND channel_id = ?2 AND request_id = ?3
                      AND (visibility_seq IS NULL OR visibility_seq >= ?4)"
            ),
            params![scope.project, scope.channel, id, scope.visible_from],
            Request::row,
        )
        .optional())?
    .ok_or(AuthError::NotFound)
}

fn inbox(tx: &Transaction<'_>, scope: &Scope<'_>) -> Result<Value, AuthError> {
    let mut query = db(tx.prepare_cached(&format!(
        "{REQUEST} r WHERE project_id = ?1 AND channel_id = ?2
           AND (visibility_seq IS NULL OR visibility_seq >= ?5) AND (
             (?4 AND NOT EXISTS (SELECT 1 FROM fleet_broker_steps WHERE request_id = r.request_id AND action = 'relay'))
             OR requester_role = ?3
             OR EXISTS (SELECT 1 FROM fleet_broker_steps WHERE request_id = r.request_id AND action = 'forward' AND target_role = ?3)
         )
         ORDER BY created_at, request_id LIMIT 21"
    )))?;
    let rows = db(query.query_map(
        params![
            scope.project,
            scope.channel,
            scope.role,
            scope.coordinator_revision.is_some(),
            scope.visible_from,
        ],
        Request::row,
    ))?;
    let mut requests = db(rows.collect::<rusqlite::Result<Vec<_>>>())?;
    let more = requests.len() > 20;
    requests.truncate(20);
    let mut views = Vec::with_capacity(requests.len());
    for request in requests {
        let view = evidence(tx, &request)?;
        views.push(permitted_view(scope, &request, view));
    }
    Ok(json!({"requests":views,"coordinator_revision":scope.coordinator_revision,"has_more":more}))
}

fn checked_body(
    tx: &Transaction<'_>,
    context: &AuthContext,
    channel: &str,
    body: &str,
) -> Result<(), AuthError> {
    if body.trim().is_empty() || body.len() > BODY_BYTES {
        return Err(AuthError::InvalidPayload);
    }
    super::content_policy::channel_policy(tx, &context.org.org_id, channel)?.scan(
        Field::Body,
        body,
        None,
    )?;
    Ok(())
}

pub(super) fn run(
    tx: &Transaction<'_>,
    context: &AuthContext,
    scope: Scope<'_>,
    input: Input,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let channel = membership::resolve_channel(tx, &context.org.org_id, scope.channel)?
        .ok_or(AuthError::NotFound)?;
    if channel.phase == "purging" {
        return Err(AuthError::NotFound);
    }
    if matches!(input, Input::Inbox) {
        return inbox(tx, &scope);
    }
    if channel.phase != "open" || channel.state != membership::ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    let stamp = rfc3339_utc(now);
    let name = super::people::display_name(tx, &context.account_id)?;
    let (action, id, operation_id, target, revision, body) = match input {
        Input::Inbox => return inbox(tx, &scope),
        Input::Ask {
            operation_id,
            body,
            role,
        } => {
            checked_body(tx, context, scope.channel, &body)?;
            let operation_id = super::shared_tasks::uuid(&operation_id)?;
            if let Some(role) = &role
                && !role_exists(tx, scope.project, role)?
            {
                return Err(AuthError::InvalidRecipient);
            }
            let previous = db(tx.query_row(
                &format!("{REQUEST} WHERE project_id = ?1 AND requester_account = ?2 AND operation_id = ?3"),
                params![scope.project, context.account_id, operation_id], Request::row,
            ).optional())?;
            if let Some(previous) = previous {
                if previous.body != body
                    || previous.requested != role
                    || previous.role.as_deref() != Some(scope.role)
                {
                    return Err(AuthError::OperationConflict);
                }
                let value = evidence(tx, &previous)?;
                return Ok(
                    json!({"request":permitted_view(&scope, &previous, value),"replayed":true}),
                );
            }
            let id = Uuid::new_v4().to_string();
            db(tx.execute(
                "INSERT INTO fleet_broker_requests VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'null',?10,NULL)",
                params![
                    id,
                    scope.project,
                    scope.channel,
                    scope.role,
                    context.account_id,
                    name,
                    operation_id,
                    role,
                    body,
                    stamp
                ],
            ))?;
            let row = request_by_id(tx, &scope, &id)?;
            return Ok(json!({"request":evidence(tx, &row)?,"replayed":false}));
        }
        Input::Forward {
            broker_id,
            operation_id,
            role,
            coordinator_revision,
            body,
        } => (
            "forward",
            broker_id,
            operation_id,
            Some(role),
            Some(coordinator_revision),
            body,
        ),
        Input::Answer {
            broker_id,
            operation_id,
            body,
        } => ("answer", broker_id, operation_id, None, None, body),
        Input::Relay {
            broker_id,
            operation_id,
            coordinator_revision,
            body,
        } => (
            "relay",
            broker_id,
            operation_id,
            None,
            Some(coordinator_revision),
            body,
        ),
    };
    if let Some(revision) = revision {
        let current = scope
            .coordinator_revision
            .ok_or(AuthError::NotCoordinator)?;
        if current != revision {
            return Err(AuthError::CoordinatorSuperseded);
        }
    }
    let id = super::shared_tasks::uuid(&id)?;
    let operation = super::shared_tasks::uuid(&operation_id)?;
    let request = request_by_id(tx, &scope, &id)?;
    let existing = evidence(tx, &request)?;
    if action == "answer" && existing["forward"]["target_role"].as_str() != Some(scope.role) {
        return Err(AuthError::NotFound);
    }
    let saved_op: Option<String> = db(tx
        .query_row(
            "SELECT operation_id FROM fleet_broker_steps WHERE request_id = ?1 AND action = ?2",
            params![id, action],
            |row| row.get(0),
        )
        .optional())?;
    if let Some(saved_op) = saved_op {
        if saved_op != operation
            || existing[action]["body"] != body
            || existing[action]["target_role"].as_str() != target.as_deref()
            || existing[action]["author"]["account_id"] != context.account_id
        {
            return Err(AuthError::OperationConflict);
        }
        return Ok(json!({"request":permitted_view(&scope, &request, existing),"replayed":true}));
    }
    if !existing["relay"].is_null()
        || (action == "relay" && !existing["forward"].is_null() && existing["answer"].is_null())
    {
        return Err(AuthError::OperationConflict);
    }
    if let Some(role) = &target
        && (role == scope.role || !role_exists(tx, scope.project, role)?)
    {
        return Err(AuthError::InvalidRecipient);
    }
    if let Some(role) = &target
        && let Some(reviewer) = existing["source"]["assigned_reviewer_id"].as_str()
    {
        let mailbox: Option<String> = db(tx.query_row(
            "SELECT mailbox_agent_id FROM role_leases WHERE project_id = ?1 AND role_name = ?2",
            params![scope.project, role],
            |row| row.get(0),
        ))?;
        if mailbox.as_deref() != Some(reviewer) {
            return Err(AuthError::InvalidRecipient);
        }
    }
    checked_body(tx, context, scope.channel, &body)?;
    db(tx.execute(
        "INSERT INTO fleet_broker_steps VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            id,
            action,
            operation,
            scope.role,
            context.account_id,
            name,
            revision,
            target,
            body,
            stamp
        ],
    ))?;
    Ok(
        json!({"request":permitted_view(&scope, &request, evidence(tx, &request)?),"replayed":false}),
    )
}

pub(super) struct Notice<'a> {
    pub channel: &'a str,
    pub original_agent: &'a str,
    pub reviewer: Option<&'a str>,
    pub id: &'a str,
    pub body: &'a str,
    pub source: Value,
    pub visibility: i64,
}

pub(super) fn enqueue_notice(
    tx: &Transaction<'_>,
    context: &AuthContext,
    notice: Notice<'_>,
    now: SystemTime,
) -> Result<Option<String>, AuthError> {
    let Some(project) = project(tx, notice.channel)? else {
        return Ok(None);
    };
    checked_body(tx, context, notice.channel, notice.body)?;
    let requester_role: Option<String> = db(tx
        .query_row(
            "SELECT role_name FROM role_leases
         WHERE project_id = ?1 AND mailbox_agent_id = ?2 AND account_id = ?3 AND device_id = ?4
         ORDER BY role_name LIMIT 1",
            params![
                project,
                notice.original_agent,
                context.account_id,
                context.device_id
            ],
            |row| row.get(0),
        )
        .optional())?;
    let target_role: Option<String> = if let Some(agent) = notice.reviewer {
        db(tx
            .query_row(
                "SELECT role_name FROM role_leases
             WHERE project_id = ?1 AND mailbox_agent_id = ?2 AND status IN ('active','offline')
             ORDER BY role_name LIMIT 1",
                params![project, agent],
                |row| row.get(0),
            )
            .optional())?
    } else {
        None
    };
    let name = super::people::display_name(tx, &context.account_id)?;
    let id = Uuid::new_v4().to_string();
    let operation = format!(
        "notice:{}:{}",
        notice.source["kind"].as_str().unwrap_or_default(),
        notice.id
    );
    db(tx.execute(
        "INSERT INTO fleet_broker_requests VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            id,
            project,
            notice.channel,
            requester_role,
            context.account_id,
            name,
            operation,
            target_role,
            notice.body,
            notice.source.to_string(),
            rfc3339_utc(now),
            notice.visibility
        ],
    ))?;
    Ok(Some(id))
}
