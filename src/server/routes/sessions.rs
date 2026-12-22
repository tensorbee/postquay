//! Session, device alias and agent identity routes (F-064).
//!
//! Every handler takes the `AuthContext` from the tenant extractor. Identity is
//! derived from the token, membership, agent and device rows; only the fields
//! documented for the route are accepted. Unknown fields are `invalid_payload`
//! before any lookup or write.

use crate::server::AppState;
use crate::server::agents::{AssignAgentInput, RenameAgentInput};
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::sessions::{self, CreateSessionInput, SessionRecord};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

pub async fn create_session(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_create_session(&value) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_create_session(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(record)) => (StatusCode::CREATED, Json(session_json(&record))).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn heartbeat(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(session_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_heartbeat_session(context, session_id) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(record)) => Json(session_json(&record)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn end_session(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(session_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_end_session(context, session_id) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(record)) => Json(session_json(&record)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn patch_device(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(device_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let hostname_label = match parse_device_label(&value) {
        Ok(label) => label,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime
        .writer
        .try_patch_device(context, device_id, hostname_label)
    {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok((device_id, hostname_label))) => Json(json!({
            "device_id": device_id,
            "hostname_label": hostname_label,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn rename_agent(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, agent_id)): Path<(String, String)>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_rename(&value) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime
        .writer
        .try_rename_agent(context, channel_id, agent_id, input)
    {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(json!({
            "agent_id": result.agent_id,
            "agent": result.agent,
            "replayed": result.replayed,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn assign_agent(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, agent_id)): Path<(String, String)>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_assign(&value) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime
        .writer
        .try_assign_agent(context, channel_id, agent_id, input)
    {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(json!({
            "agent_id": result.agent_id,
            "account_id": result.account_id,
            "replayed": result.replayed,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

fn session_json(record: &SessionRecord) -> Value {
    json!({
        "session_id": record.session_id,
        "channel_id": record.channel_id,
        "agent_id": record.agent_id,
        "device_id": record.device_id,
        "hostname": record.hostname_label,
        "tool": record.tool_label,
        "status": record.status.as_str(),
        "started_at": record.started_at,
        "last_seen": record.last_seen,
        "ended_at": record.ended_at,
    })
}

fn parse_create_session(value: &Value) -> Result<CreateSessionInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    let allowed = ["channel_id", "agent_id", "tool_label"];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }
    let channel_id = object
        .get("channel_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    let agent_id = object
        .get("agent_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    if uuid::Uuid::parse_str(channel_id).is_err() || uuid::Uuid::parse_str(agent_id).is_err() {
        return Err(AuthError::InvalidPayload);
    }
    let tool_label = match object.get("tool_label") {
        None | Some(Value::Null) => None,
        Some(Value::String(label)) => {
            sessions::validate_tool_label(label)?;
            Some(label.clone())
        }
        Some(_) => return Err(AuthError::InvalidPayload),
    };
    Ok(CreateSessionInput {
        channel_id: channel_id.to_owned(),
        agent_id: agent_id.to_owned(),
        tool_label,
    })
}

fn parse_device_label(value: &Value) -> Result<String, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.keys().any(|key| key != "hostname_label") {
        return Err(AuthError::InvalidPayload);
    }
    let hostname_label = object
        .get("hostname_label")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    sessions::validate_hostname_label(hostname_label)?;
    Ok(hostname_label.to_owned())
}

fn parse_rename(value: &Value) -> Result<RenameAgentInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    let allowed = ["name", "operation_id"];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    if !crate::names::is_valid_short_name(name) {
        return Err(AuthError::InvalidName);
    }
    let operation_id = object
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    sessions::validate_operation_id(operation_id)?;
    Ok(RenameAgentInput {
        name: name.to_owned(),
        operation_id: operation_id.to_owned(),
    })
}

fn parse_assign(value: &Value) -> Result<AssignAgentInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    let allowed = ["account_id", "operation_id"];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }
    let account_id = object
        .get("account_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    if uuid::Uuid::parse_str(account_id).is_err() {
        return Err(AuthError::InvalidPayload);
    }
    let operation_id = object
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    sessions::validate_operation_id(operation_id)?;
    Ok(AssignAgentInput {
        account_id: account_id.to_owned(),
        operation_id: operation_id.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_bodies_reject_caller_identity_fields() {
        for body in [
            json!({"channel_id": "not-a-uuid", "agent_id": "x"}),
            json!({"channel_id": "00000000-0000-4000-8000-000000000001"}),
            json!({"agent_id": "00000000-0000-4000-8000-000000000002"}),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "account_id": "forged"
            }),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "device_id": "forged"
            }),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "username": "forged"
            }),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "hostname": "forged"
            }),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "agent_name": "forged"
            }),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "sender": "forged"
            }),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "from": "forged"
            }),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "tool_label": "line\nbreak"
            }),
            json!({
                "channel_id": "00000000-0000-4000-8000-000000000001",
                "agent_id": "00000000-0000-4000-8000-000000000002",
                "tool_label": "bidi\u{202e}"
            }),
        ] {
            assert_eq!(
                parse_create_session(&body).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
        let valid = parse_create_session(&json!({
            "channel_id": "00000000-0000-4000-8000-000000000001",
            "agent_id": "00000000-0000-4000-8000-000000000002",
            "tool_label": "codex",
        }))
        .expect("valid");
        assert_eq!(valid.tool_label.as_deref(), Some("codex"));
    }

    #[test]
    fn rename_and_assign_bodies_are_bounded_and_validated() {
        assert_eq!(
            parse_rename(&json!({"name": "Infra", "operation_id": "op-1"})).unwrap_err(),
            AuthError::InvalidName
        );
        for body in [
            json!({"name": "infra"}),
            json!({"operation_id": "op-1"}),
            json!({"name": "infra", "operation_id": "op-1", "account_id": "forged"}),
            json!({"name": "infra", "operation_id": "line\nbreak"}),
            json!({"name": "infra", "operation_id": "op-1", "sender": "forged"}),
        ] {
            assert_eq!(
                parse_rename(&body).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
        for body in [
            json!({"account_id": "not-a-uuid", "operation_id": "op-1"}),
            json!({"account_id": "00000000-0000-4000-8000-000000000001"}),
            json!({"operation_id": "op-1"}),
            json!({
                "account_id": "00000000-0000-4000-8000-000000000001",
                "operation_id": "op-1",
                "username": "forged"
            }),
            json!({
                "account_id": "00000000-0000-4000-8000-000000000001",
                "operation_id": "op-1",
                "hostname": "forged"
            }),
        ] {
            assert_eq!(
                parse_assign(&body).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
        let rename =
            parse_rename(&json!({"name": "infra", "operation_id": "op-1"})).expect("valid");
        assert_eq!(rename.name, "infra");
        let assign = parse_assign(&json!({
            "account_id": "00000000-0000-4000-8000-000000000001",
            "operation_id": "op-1",
        }))
        .expect("valid");
        assert_eq!(assign.operation_id, "op-1");
    }

    #[test]
    fn device_labels_reject_controls_and_unknown_fields() {
        for body in [
            json!({"hostname_label": ""}),
            json!({"hostname_label": " padded"}),
            json!({"hostname_label": "line\nbreak"}),
            json!({"hostname_label": "bidi\u{202e}"}),
            json!({"hostname_label": "synthetic-host", "device_id": "forged"}),
            json!({"hostname_label": "synthetic-host", "account_id": "forged"}),
            json!({}),
        ] {
            assert_eq!(
                parse_device_label(&body).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
        assert_eq!(
            parse_device_label(&json!({"hostname_label": "synthetic-host"})).expect("valid"),
            "synthetic-host"
        );
    }
}
