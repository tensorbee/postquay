//! Channel creation, joins and the minimal tenant reads (F-021).
//!
//! Every handler takes the `AuthContext` from the tenant extractor. The
//! organisation always comes from the token; another organisation's channel is
//! the uniform 404. Caller-supplied identity fields are rejected before any
//! lookup or write (R12).

use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::membership::{
    self, ChannelAccess, ChannelMembershipResult, ChannelVisibility, CreateChannelInput,
    HistoryPolicy, JoinChannelInput, MAX_EVENT_PAGE,
};
use crate::server::roster;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::collections::HashMap;

pub async fn create_channel(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_create_channel(&value) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_create_channel(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => {
            let status = if result.replayed {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            (status, Json(membership_json(&result))).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn list_channels(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        membership::list_channels(&connection, &context)
    })
    .await;
    match result {
        Ok(Ok(channels)) => Json(json!({
            "channels": channels.iter().map(access_json).collect::<Vec<_>>(),
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn channel_detail(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        membership::channel_detail(&connection, &context, &channel_id)
    })
    .await;
    match result {
        Ok(Ok(channel)) => Json(access_json(&channel)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// The durable proof of a purge (F-042, S7-R6). The caller must be an active
/// member of the pinned organisation. A live channel is answered only to an
/// active channel member; another organisation, a revoked membership, a caller
/// without a channel membership or an unknown channel is the uniform 404. A
/// purged channel's tombstone is organisation-scoped, because the purge deleted
/// the memberships that would prove past access. A 404 alone never proves a
/// purge: only this tombstone does.
pub async fn tombstone(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
) -> Response {
    if uuid::Uuid::parse_str(&channel_id).is_err() {
        return AuthError::NotFound.into_response();
    }
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let org_id = context.org.org_id.clone();
    let account_id = context.account_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        // A tombstone proves a purge to any active organisation member: the
        // purge removed the channel and its memberships, so membership cannot
        // prove past access (S7-R6).
        let tombstone = connection
            .query_row(
                "SELECT generation, purged_at, outcome
                 FROM channel_tombstones
                 WHERE channel_id = ?1 AND org_id = ?2",
                rusqlite::params![channel_id, org_id],
                |row| {
                    Ok(json!({
                        "channel_id": channel_id,
                        "generation": row.get::<_, i64>(0)?,
                        "purged_at": row.get::<_, String>(1)?,
                        "outcome": row.get::<_, String>(2)?,
                    }))
                },
            )
            .optional()
            .map_err(|_| AuthError::Internal)?;
        if tombstone.is_some() {
            return Ok(tombstone);
        }
        // A live channel is private to its active members, like every other
        // channel route. A non-member gets the same uniform 404 as another
        // organisation, so this route cannot reveal the channel (S7-R6).
        connection
            .query_row(
                "SELECT c.generation
                 FROM channels c
                 JOIN channel_memberships m ON m.channel_id = c.channel_id
                 WHERE c.channel_id = ?1 AND c.org_id = ?2 AND m.account_id = ?3
                   AND m.state = 'active'",
                rusqlite::params![channel_id, org_id, account_id],
                |row| {
                    Ok(json!({
                        "channel_id": channel_id,
                        "generation": row.get::<_, i64>(0)?,
                        "purged_at": Value::Null,
                        "outcome": "present",
                    }))
                },
            )
            .optional()
            .map_err(|_| AuthError::Internal)
    })
    .await;
    match result {
        Ok(Ok(Some(value))) => Json(value).into_response(),
        Ok(Ok(None)) => AuthError::NotFound.into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn roster(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let now = state.clock().now();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        roster::roster_part(
            &connection,
            &context,
            &channel_id,
            now,
            roster::MAX_SESSIONS,
        )
    })
    .await;
    match result {
        Ok(Ok((agents, truncated))) => Json(json!({
            "agents": agents.iter().map(roster_json).collect::<Vec<_>>(),
            // Only the sessions seen last are listed then.
            "truncated": truncated,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn events(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (after_seq, thread_id) = match parse_events_query(&query) {
        Ok(parsed) => parsed,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let reader_context = context.clone();
    let reader_channel = channel_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        let page = crate::server::sync::events_page(
            &connection,
            &reader_context,
            &reader_channel,
            after_seq,
            crate::server::sync::DEFAULT_RETAINED_FROM_SEQ,
            thread_id.as_deref(),
        )?;
        let event_ids: Vec<String> = page
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect();
        // S6-R7: the read connection decides whether this page carries an
        // undelivered notice; only then does the route submit one writer
        // transaction. A page with no such receipt submits no write.
        let needs_delivery = crate::server::coordination::has_undelivered_notice(
            &connection,
            &reader_context,
            &reader_channel,
            &event_ids,
        )
        .unwrap_or(false);
        Ok::<_, AuthError>((page, needs_delivery.then_some(event_ids)))
    })
    .await;
    match result {
        Ok(Ok((page, delivered))) => {
            if let Some(event_ids) = delivered {
                // Marking is best effort: the page is returned even if the
                // writer is unavailable or the short transaction fails.
                if let Ok(receiver) = runtime
                    .writer
                    .try_mark_notices_delivered(context, channel_id, event_ids)
                {
                    let _ = receiver.await;
                }
            }
            Json(json!({
                "events": page
                    .events
                    .iter()
                    .map(crate::server::sync::event_json)
                    .collect::<Vec<_>>(),
                "next_after_seq": page.next_after_seq,
                "head_seq": page.head_seq,
                "generation": page.generation,
                "visible_from_seq": page.visible_from_seq,
                "has_more": page.has_more,
                "retention_revision": page.retention_revision,
                "limit": MAX_EVENT_PAGE,
            }))
            .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn snapshot(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let parsed = parse_snapshot_query(&query);
    let (snapshot_head, after_seq, generation) = match parsed {
        Ok(parsed) => parsed,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        crate::server::sync::snapshot_page(
            &connection,
            &context,
            &channel_id,
            snapshot_head,
            after_seq,
            generation,
            crate::server::sync::DEFAULT_RETAINED_FROM_SEQ,
        )
    })
    .await;
    match result {
        Ok(Ok(page)) => {
            let messages = page
                .messages
                .iter()
                .map(|message| crate::server::sync::message_json(message, Some(message.seq)))
                .collect::<Vec<_>>();
            Json(json!({
                "channel_id": page.channel_id,
                "phase": page.phase,
                "generation": page.generation,
                "snapshot_head": page.snapshot_head,
                "visible_from_seq": page.visible_from_seq,
                "messages": messages,
                "next_after_seq": page.next_after_seq,
                "has_more": page.has_more,
                "retention_revision": page.retention_revision,
                "own_agents": page.own_agents.iter().map(|(agent_id, name, visible_from_seq)| json!({
                    "agent_id": agent_id,
                    "name": name,
                    "visible_from_seq": visible_from_seq,
                })).collect::<Vec<_>>(),
            }))
            .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn join(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_join(&value) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_join_channel(context, channel_id, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => {
            let status = if result.replayed {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            (status, Json(membership_json(&result))).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// The public channel fields. No identity field is accepted from the caller.
pub fn access_json(channel: &ChannelAccess) -> Value {
    json!({
        "channel_id": channel.channel_id,
        "name": channel.name,
        "display_name": channel.display_name,
        "generation": channel.generation,
        "role": channel.role.as_str(),
        "visibility": channel.visibility.as_str(),
        "history_policy": channel.history_policy.as_str(),
        "visible_from_seq": channel.visible_from_seq,
        "state": channel.state.as_str(),
        "phase": channel.phase,
        "archived_at": channel.archived_at,
        "restore_deadline": channel.restore_deadline,
    })
}

pub(crate) fn membership_json(result: &ChannelMembershipResult) -> Value {
    let mut body = access_json(&result.channel);
    body["agent_id"] = json!(result.agent_id);
    body["agent"] = json!(result.agent_name);
    body["replayed"] = json!(result.replayed);
    body
}

fn roster_json(entry: &roster::RosterRow) -> Value {
    json!({
        "agent_id": entry.agent_id,
        "agent": entry.agent,
        "name": entry.name,
        "kind": entry.kind,
        "account_id": entry.account_id,
        "username": entry.username,
        "hostname": entry.hostname,
        "device_id": entry.device_id,
        "session_id": entry.session_id,
        "tool": entry.tool,
        "status": entry.status.as_str(),
        "last_seen": entry.last_seen,
        "retired": entry.retired,
    })
}

fn parse_create_channel(value: &Value) -> Result<CreateChannelInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    let allowed = [
        "name",
        "display_name",
        "visibility",
        "history_policy",
        "agent",
        "operation_id",
        "join_existing",
    ];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    let agent = object
        .get("agent")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    let display_name = match object.get("display_name") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(AuthError::InvalidPayload),
    };
    let visibility = match object.get("visibility") {
        None | Some(Value::Null) => ChannelVisibility::Private,
        Some(Value::String(value)) => {
            ChannelVisibility::parse(value).ok_or(AuthError::InvalidPayload)?
        }
        Some(_) => return Err(AuthError::InvalidPayload),
    };
    let history_policy = match object.get("history_policy") {
        None | Some(Value::Null) => HistoryPolicy::FromJoin,
        Some(Value::String(value)) => {
            HistoryPolicy::parse(value).ok_or(AuthError::InvalidPayload)?
        }
        Some(_) => return Err(AuthError::InvalidPayload),
    };
    let operation_id = match object.get("operation_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(AuthError::InvalidPayload),
    };
    let join_existing = match object.get("join_existing") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(AuthError::InvalidPayload),
    };
    let input = CreateChannelInput {
        join_existing,
        name: name.to_owned(),
        display_name,
        visibility,
        history_policy,
        agent_name: agent.to_owned(),
        operation_id,
    };
    membership::validate_create_input(&input)?;
    Ok(input)
}

fn parse_join(value: &Value) -> Result<JoinChannelInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.keys().any(|key| key != "agent_name") {
        return Err(AuthError::InvalidPayload);
    }
    let agent_name = object
        .get("agent_name")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    if !crate::names::is_valid_short_name(agent_name) {
        return Err(AuthError::InvalidName);
    }
    Ok(JoinChannelInput {
        agent_name: agent_name.to_owned(),
    })
}

fn parse_snapshot_query(
    query: &HashMap<String, String>,
) -> Result<(Option<i64>, i64, Option<i64>), AuthError> {
    for key in query.keys() {
        if !matches!(key.as_str(), "snapshot_head" | "after_seq" | "generation") {
            return Err(AuthError::InvalidRequest);
        }
    }
    let mut snapshot_head = None;
    if let Some(value) = query.get("snapshot_head") {
        let parsed: i64 = value.parse().map_err(|_| AuthError::InvalidRequest)?;
        if parsed < 0 {
            return Err(AuthError::InvalidRequest);
        }
        snapshot_head = Some(parsed);
    }
    let after_seq = match query.get("after_seq") {
        None => 0,
        Some(value) => {
            let parsed: i64 = value.parse().map_err(|_| AuthError::InvalidRequest)?;
            if parsed < 0 {
                return Err(AuthError::InvalidRequest);
            }
            parsed
        }
    };
    let mut generation = None;
    if let Some(value) = query.get("generation") {
        let parsed: i64 = value.parse().map_err(|_| AuthError::InvalidRequest)?;
        if parsed < 1 {
            return Err(AuthError::InvalidRequest);
        }
        generation = Some(parsed);
    }
    Ok((snapshot_head, after_seq, generation))
}

fn parse_events_query(query: &HashMap<String, String>) -> Result<(i64, Option<String>), AuthError> {
    for key in query.keys() {
        if !matches!(key.as_str(), "after_seq" | "thread_id") {
            return Err(AuthError::InvalidRequest);
        }
    }
    let after_seq = match query.get("after_seq") {
        None => 0,
        Some(value) => {
            let after_seq: i64 = value.parse().map_err(|_| AuthError::InvalidRequest)?;
            if after_seq < 0 {
                return Err(AuthError::InvalidRequest);
            }
            after_seq
        }
    };
    let thread_id = match query.get("thread_id") {
        None => None,
        Some(value) => {
            if uuid::Uuid::parse_str(value).is_err() {
                return Err(AuthError::InvalidRequest);
            }
            Some(value.clone())
        }
    };
    Ok((after_seq, thread_id))
}

fn parse_account_leave(
    value: &Value,
    channel_id: String,
) -> Result<crate::server::account_leave::AccountLeaveInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    if object.contains_key("account_id") || object.contains_key("agent_id") {
        return Err(AuthError::InvalidPayload);
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "operation_id" | "transfer_admin_to_agent_id"))
    {
        return Err(AuthError::InvalidPayload);
    }
    let operation_id = object
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    let transfer_admin_to_agent_id = match object.get("transfer_admin_to_agent_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(AuthError::InvalidPayload),
    };
    Ok(crate::server::account_leave::AccountLeaveInput {
        channel_id,
        operation_id,
        transfer_admin_to_agent_id,
    })
}

/// `POST /v1/channels/{channel_id}/account-leave`.
pub async fn account_leave(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_account_leave(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_account_leave(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_channel_refuses_caller_identity_fields() {
        for body in [
            json!({"name": "infra", "agent": "infra", "account_id": "forged"}),
            json!({"name": "infra", "agent": "infra", "device_id": "forged"}),
            json!({"name": "infra", "agent": "infra", "org_id": "forged"}),
            json!({"name": "infra", "agent": "infra", "agent_id": "forged"}),
            json!({"name": "infra", "agent": "infra", "role": "admin"}),
            json!({"name": "infra", "agent": "infra", "username": "forged"}),
            json!({"name": "infra", "agent": "infra", "hostname": "forged"}),
            json!({"name": "infra", "agent": "infra", "sender": "forged"}),
        ] {
            assert_eq!(
                parse_create_channel(&body).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
    }

    #[test]
    fn account_leave_refuses_a_session_and_caller_identity_fields() {
        let channel = "00000000-0000-4000-8000-0000000000c1".to_owned();
        assert_eq!(
            parse_account_leave(
                &json!({"operation_id": "00000000-0000-4000-8000-0000000000f1", "session_id": "s"}),
                channel.clone(),
            )
            .unwrap_err(),
            AuthError::OperatorForbidden
        );
        for body in [
            json!({"operation_id": "00000000-0000-4000-8000-0000000000f1", "account_id": "forged"}),
            json!({"operation_id": "00000000-0000-4000-8000-0000000000f1", "agent_id": "forged"}),
            json!({"operation_id": "00000000-0000-4000-8000-0000000000f1", "name": "forged"}),
            json!({"transfer_admin_to_agent_id": "00000000-0000-4000-8000-0000000000a2"}),
            json!({"operation_id": "op", "transfer_admin_to_agent_id": 7}),
        ] {
            assert!(
                matches!(
                    parse_account_leave(&body, channel.clone()).unwrap_err(),
                    AuthError::InvalidPayload
                ),
                "{body}"
            );
        }
        let input = parse_account_leave(
            &json!({
                "operation_id": "00000000-0000-4000-8000-0000000000f1",
                "transfer_admin_to_agent_id": "00000000-0000-4000-8000-0000000000a2",
            }),
            channel.clone(),
        )
        .expect("valid");
        assert_eq!(
            input.transfer_admin_to_agent_id.as_deref(),
            Some("00000000-0000-4000-8000-0000000000a2")
        );
        let input = parse_account_leave(
            &json!({"operation_id": "00000000-0000-4000-8000-0000000000f1"}),
            channel,
        )
        .expect("valid");
        assert_eq!(input.transfer_admin_to_agent_id, None);
    }

    #[test]
    fn create_channel_defaults_to_private_and_from_join() {
        let input =
            parse_create_channel(&json!({"name": "infra", "agent": "infra"})).expect("valid");
        assert_eq!(input.visibility, ChannelVisibility::Private);
        assert_eq!(input.history_policy, HistoryPolicy::FromJoin);
        assert_eq!(input.display_name, None);
        assert_eq!(input.operation_id, None);

        let input = parse_create_channel(&json!({
            "name": "infra",
            "display_name": "Infrastructure",
            "visibility": "team_open",
            "history_policy": "full",
            "agent": "infra",
            "operation_id": "op-1",
        }))
        .expect("valid");
        assert_eq!(input.visibility, ChannelVisibility::TeamOpen);
        assert_eq!(input.history_policy, HistoryPolicy::Full);
        assert_eq!(input.display_name.as_deref(), Some("Infrastructure"));
        assert_eq!(input.operation_id.as_deref(), Some("op-1"));
    }

    #[test]
    fn create_channel_rejects_invalid_names_and_values() {
        for body in [
            json!({"name": "Infra", "agent": "infra"}),
            json!({"name": "infra", "agent": "agent name"}),
            json!({"name": "", "agent": "infra"}),
            json!({"name": "infra"}),
            json!({"agent": "infra"}),
            json!({"name": "infra", "agent": "infra", "display_name": "line\nbreak"}),
            json!({"name": "infra", "agent": "infra", "display_name": ""}),
            json!({"name": "infra", "agent": "infra", "visibility": "public"}),
            json!({"name": "infra", "agent": "infra", "history_policy": "all"}),
            json!({"name": "infra", "agent": "infra", "operation_id": "line\nbreak"}),
        ] {
            let error = parse_create_channel(&body).unwrap_err();
            assert!(
                matches!(error, AuthError::InvalidName | AuthError::InvalidPayload),
                "{body}: {error:?}"
            );
        }
    }

    #[test]
    fn join_refuses_identity_fields_and_invalid_names() {
        for body in [
            json!({"agent_name": "infra", "account_id": "forged"}),
            json!({"agent_name": "Infra"}),
            json!({}),
        ] {
            assert!(
                matches!(
                    parse_join(&body).unwrap_err(),
                    AuthError::InvalidPayload | AuthError::InvalidName
                ),
                "{body}"
            );
        }
        assert_eq!(
            parse_join(&json!({"agent_name": "infra"})).expect("valid"),
            JoinChannelInput {
                agent_name: "infra".to_owned()
            }
        );
    }

    #[test]
    fn the_events_page_is_bounded_and_only_accepts_after_seq_and_thread_id() {
        let mut query = HashMap::new();
        assert_eq!(parse_events_query(&query).expect("default"), (0, None));
        query.insert("after_seq".to_owned(), "12".to_owned());
        assert_eq!(parse_events_query(&query).expect("twelve"), (12, None));
        for value in ["-1", "many"] {
            query.insert("after_seq".to_owned(), value.to_owned());
            assert_eq!(
                parse_events_query(&query).unwrap_err(),
                AuthError::InvalidRequest
            );
        }
        query.clear();
        query.insert("limit".to_owned(), "10".to_owned());
        assert_eq!(
            parse_events_query(&query).unwrap_err(),
            AuthError::InvalidRequest
        );
        query.clear();
        query.insert(
            "thread_id".to_owned(),
            "11111111-1111-4111-8111-111111111111".to_owned(),
        );
        assert_eq!(
            parse_events_query(&query).expect("thread"),
            (0, Some("11111111-1111-4111-8111-111111111111".to_owned()))
        );
        query.insert("thread_id".to_owned(), "not-a-uuid".to_owned());
        assert_eq!(
            parse_events_query(&query).unwrap_err(),
            AuthError::InvalidRequest
        );
    }
}
