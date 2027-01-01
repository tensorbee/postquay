//! Immutable, scoped requests and operator decisions for agent actions.

use super::{context::AuthContext, error::AuthError, events, membership};
use crate::content_guard::{Field, Policy, Violation};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    time::{Duration, SystemTime},
};
use uuid::Uuid;

const REQUEST_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    operation_id: String,
    action_class: String,
    target: String,
    scope: String,
    digest: String,
    reason: Option<String>,
}

impl Input {
    pub(crate) fn valid(&self) -> bool {
        super::is_uuid(&self.operation_id)
            && safe(&self.action_class, 64)
            && safe(&self.target, 256)
            && safe(&self.scope, 256)
            && self.digest.len() == 64
            && self.digest.bytes().all(|b| b.is_ascii_hexdigit())
            && self.reason.as_deref().is_none_or(|text| safe(text, 1024))
    }

    pub(crate) fn check_content(&self, policy: &Policy) -> Result<(), Violation> {
        for text in [&self.action_class, &self.target, &self.scope]
            .into_iter()
            .map(String::as_str)
            .chain(self.reason.as_deref())
        {
            policy.scan(Field::Decision, text, None)?;
        }
        Ok(())
    }
}

fn safe(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= max
        && !text.chars().any(crate::terminal_text::controls_the_screen)
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Decision {
    Approved,
    Rejected,
}

impl Decision {
    pub fn label(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Method {
    Password,
    Passkey,
}

impl Method {
    fn label(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Passkey => "passkey",
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Request {
    pub request_id: String,
    pub org_id: String,
    pub project_id: String,
    pub project: String,
    pub channel_id: String,
    pub role: String,
    pub action_class: String,
    pub target: String,
    pub scope: String,
    pub artifact_digest: String,
    pub request_digest: String,
    pub reason: Option<String>,
    pub requested_at: String,
    pub expires_at: String,
}

fn db<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

pub(crate) fn lookup(connection: &Connection, id: &str) -> Result<Option<Request>, AuthError> {
    if !super::is_uuid(id) {
        return Ok(None);
    }
    db(connection
        .query_row(
            "SELECT r.request_id, p.org_id, p.project_id, p.name, r.channel_id, r.role_name,
                r.action_class, r.target, r.scope, r.artifact_digest, r.request_digest,
                r.reason, r.requested_at, r.expires_at
         FROM fleet_action_requests r JOIN projects p ON p.project_id = r.project_id
         WHERE r.request_id = ?1",
            [id],
            |row| {
                Ok(Request {
                    request_id: row.get(0)?,
                    org_id: row.get(1)?,
                    project_id: row.get(2)?,
                    project: row.get(3)?,
                    channel_id: row.get(4)?,
                    role: row.get(5)?,
                    action_class: row.get(6)?,
                    target: row.get(7)?,
                    scope: row.get(8)?,
                    artifact_digest: row.get(9)?,
                    request_digest: row.get(10)?,
                    reason: row.get(11)?,
                    requested_at: row.get(12)?,
                    expires_at: row.get(13)?,
                })
            },
        )
        .optional())
}

pub(crate) fn required(connection: &Connection, id: &str) -> Result<Request, AuthError> {
    lookup(connection, id)?.ok_or(AuthError::NotFound)
}

pub(crate) fn authorize(
    connection: &Connection,
    request: &Request,
    org: &str,
    operator: &str,
) -> Result<(), AuthError> {
    if org != request.org_id {
        return Err(AuthError::NotFound);
    }
    let allowed: bool = db(connection.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM project_memberships pm
            JOIN projects p ON p.project_id = pm.project_id
            JOIN org_memberships m ON m.org_id = p.org_id AND m.account_id = pm.account_id
            JOIN channels c ON c.channel_id = ?4 AND c.project_id = pm.project_id
            JOIN channel_memberships cm ON cm.channel_id = c.channel_id AND cm.account_id = m.account_id
            WHERE pm.project_id = ?1 AND pm.account_id = ?2 AND p.org_id = ?3
              AND pm.can_admin = 1 AND m.state = 'active' AND m.kind = 'human' AND cm.state = 'active'
        )",
        params![request.project_id, operator, org, request.channel_id],
        |row| row.get(0),
    ))?;
    allowed.then_some(()).ok_or(AuthError::NotFound)
}

pub(crate) fn open_channel(connection: &Connection, request: &Request) -> Result<(), AuthError> {
    let channel = membership::resolve_channel(connection, &request.org_id, &request.channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != membership::ChannelState::Open || channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    Ok(())
}

impl Request {
    pub(crate) fn challenge_subject(&self, decision: Decision) -> String {
        format!(
            "action:{}:{}:{}",
            self.request_id,
            self.request_digest,
            decision.label()
        )
    }

    pub(crate) fn ensure_pending_time(&self, now: SystemTime) -> Result<(), AuthError> {
        if self.expires_at <= events::rfc3339_utc(now) {
            Err(AuthError::StalePreview { reason: "expired" })
        } else {
            Ok(())
        }
    }
}

pub(crate) fn view(
    connection: &Connection,
    request: &Request,
    now: SystemTime,
) -> Result<Value, AuthError> {
    Ok(json!({
        "request": request,
        "expired": request.expires_at <= events::rfc3339_utc(now),
        "decision": read_decision(connection, &request.request_id)?,
        "review_path": format!("/action-approval/{}", request.request_id),
    }))
}

#[allow(clippy::too_many_arguments)] // The authenticated role fence and bound channel are required.
pub(super) fn submit(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    channel: &str,
    fence: &super::fleet::Fence,
    mut input: Input,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if !input.valid() {
        return Err(AuthError::InvalidPayload);
    }
    membership::require_channel_member_read(tx, context, channel)?;
    let channel_project: String = db(tx.query_row(
        "SELECT project_id FROM channels WHERE channel_id = ?1",
        [channel],
        |row| row.get(0),
    ))?;
    if channel_project != project {
        return Err(AuthError::NotFound);
    }
    input.check_content(&super::content_policy::project_policy(
        tx,
        &context.org.org_id,
        project,
    )?)?;
    input.digest.make_ascii_lowercase();
    input.operation_id.make_ascii_lowercase();
    let digest = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(project, channel, &fence.role, &input))
                .map_err(|_| AuthError::Internal)?
        )
    );
    let previous: Option<(String, String)> = db(tx
        .query_row(
            "SELECT request_id, request_digest FROM fleet_action_requests
         WHERE project_id = ?1 AND role_name = ?2 AND operation_id = ?3",
            params![project, fence.role, input.operation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?;
    if let Some((id, previous_digest)) = previous {
        if previous_digest != digest {
            return Err(AuthError::OperationConflict);
        }
        return view(tx, &required(tx, &id)?, now);
    }
    let channel = membership::resolve_channel(tx, &context.org.org_id, channel)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != membership::ChannelState::Open || channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    let stamp = events::rfc3339_utc(now);
    let pending: i64 = db(tx.query_row(
        "SELECT count(*) FROM fleet_action_requests r
         LEFT JOIN fleet_action_decisions d ON d.request_id = r.request_id
         WHERE r.project_id = ?1 AND r.role_name = ?2 AND r.expires_at > ?3 AND d.request_id IS NULL",
        params![project, fence.role, stamp],
        |row| row.get(0),
    ))?;
    if pending >= 100 {
        return Err(AuthError::OrgLimit);
    }
    let id = Uuid::new_v4().to_string();
    db(tx.execute(
        "INSERT INTO fleet_action_requests VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            id,
            project,
            channel.channel_id,
            fence.role,
            context.account_id,
            context.device_id,
            fence.lease_epoch,
            input.operation_id,
            digest,
            input.action_class,
            input.target,
            input.scope,
            input.digest,
            input.reason,
            stamp,
            events::rfc3339_utc(now + REQUEST_LIFETIME)
        ],
    ))?;
    events::append_in_transaction(
        tx,
        &channel.channel_id,
        "approval_request",
        &json!({"thread_id":id,"request_id":id,"request_digest":digest}).to_string(),
        None,
        &stamp,
    )
    .map_err(|_| AuthError::Internal)?;
    view(tx, &required(tx, &id)?, now)
}

fn read_decision(connection: &Connection, id: &str) -> Result<Option<Value>, AuthError> {
    db(connection.query_row(
        "SELECT result, signed_payload, signature, public_key FROM fleet_action_decisions WHERE request_id = ?1",
        [id],
        |row| {
            let payload: String = row.get(1)?;
            Ok(json!({
                "request_id": id,
                "result": row.get::<_, String>(0)?,
                "signed_payload": payload,
                "signature": row.get::<_, String>(2)?,
                "public_key": row.get::<_, String>(3)?,
            }))
        },
    ).optional())
}

pub(crate) fn decide(
    tx: &Transaction<'_>,
    request: &Request,
    operator: &str,
    result: Decision,
    method: Method,
    directory: &Path,
    now: SystemTime,
) -> Result<Value, AuthError> {
    authorize(tx, request, &request.org_id, operator)?;
    open_channel(tx, request)?;
    if let Some(decision) = read_decision(tx, &request.request_id)? {
        if decision["result"] != result.label() {
            return Err(AuthError::OperationConflict);
        }
        return Ok(decision);
    }
    request.ensure_pending_time(now)?;
    let stamp = events::rfc3339_utc(now);
    let signed = json!({
        "version": 1, "kind":"human_decision", "request_id":request.request_id,
        "request_digest":request.request_digest, "org_id":request.org_id, "project_id":request.project_id,
        "channel_id":request.channel_id, "role":request.role, "scope":request.scope,
        "artifact_digest":request.artifact_digest, "result":result.label(),
        "operator_account_id":operator, "proof":method.label(), "decided_at":stamp,
    }).to_string();
    let (signature, key) = super::action_signer::sign(directory, signed.as_bytes())?;
    db(tx.execute(
        "INSERT INTO fleet_action_decisions VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            request.request_id,
            result.label(),
            operator,
            method.label(),
            stamp,
            signed,
            signature,
            key
        ],
    ))?;
    db(tx.execute(
        "INSERT INTO fleet_action_deliveries (request_id, project_id, role_name, decided_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![request.request_id, request.project_id, request.role, stamp],
    ))?;
    events::append_in_transaction(
        tx, &request.channel_id, "human_decision",
        &json!({
            "thread_id":request.request_id, "request_id":request.request_id, "result":result.label(),
            "signed_payload":signed, "signature":signature, "public_key":key,
        }).to_string(),
        None, &stamp,
    ).map_err(|_| AuthError::Internal)?;
    read_decision(tx, &request.request_id)?.ok_or(AuthError::Internal)
}

pub(super) fn pending(
    tx: &Transaction<'_>,
    org: &str,
    operator: &str,
    project: &str,
    now: SystemTime,
) -> Result<Vec<Request>, AuthError> {
    let mut query = db(tx.prepare(
        "SELECT r.request_id FROM fleet_action_requests r
         JOIN channels c ON c.channel_id = r.channel_id AND c.state = 'open' AND c.org_id = ?1
         JOIN channel_memberships m ON m.channel_id = c.channel_id AND m.account_id = ?2 AND m.state = 'active'
         LEFT JOIN fleet_action_decisions d ON d.request_id = r.request_id
         WHERE r.project_id = ?3 AND r.expires_at > ?4 AND d.request_id IS NULL
         ORDER BY r.requested_at, r.request_id LIMIT 50",
    ))?;
    let rows = db(query.query_map(
        params![org, operator, project, events::rfc3339_utc(now)],
        |row| row.get::<_, String>(0),
    ))?;
    rows.map(|row| required(tx, &db(row)?)).collect()
}

pub(super) fn next(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    role: &str,
    now: SystemTime,
) -> Result<Option<Value>, AuthError> {
    let id: Option<String> = db(tx.query_row(
        "SELECT d.request_id FROM fleet_action_deliveries d
         JOIN fleet_action_requests r ON r.request_id = d.request_id
         JOIN channel_memberships m ON m.channel_id = r.channel_id AND m.account_id = ?3 AND m.state = 'active'
         WHERE d.project_id = ?1 AND d.role_name = ?2 AND d.observed_at IS NULL
         ORDER BY d.decided_at, d.request_id LIMIT 1",
        params![project, role, context.account_id],
        |row| row.get(0),
    ).optional())?;
    let Some(id) = id else { return Ok(None) };
    db(tx.execute(
        "UPDATE fleet_action_deliveries SET observed_at = ?2 WHERE request_id = ?1",
        params![id, events::rfc3339_utc(now)],
    ))?;
    read_decision(tx, &id)
}
