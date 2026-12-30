//! Transfer previews, proposals, duties and the operator override (F-035).
//!
//! Four tenant routes: an expiring preview, the apply route for the five agent
//! actions, the admin-only duty creation and the admin-only, phrase-confirmed
//! override. Every mutation goes through the single writer, which re-checks the
//! membership, the open session, the preview binding, the revisions and the
//! expiry inside one transaction.

use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::duties::DutyInput;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::transitions;
use crate::server::transitions::{ApplyInput, OverrideInput, PreviewInput};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

fn object<'a>(
    value: &'a Value,
    allowed: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }
    Ok(object)
}

fn text(object: &serde_json::Map<String, Value>, name: &str) -> Result<String, AuthError> {
    object
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(AuthError::InvalidPayload)
}

fn optional_text(
    object: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<Option<String>, AuthError> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(AuthError::InvalidPayload),
    }
}

fn optional_bool(object: &serde_json::Map<String, Value>, name: &str) -> Result<bool, AuthError> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(AuthError::InvalidPayload),
    }
}

fn uuid_list(
    object: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<Vec<String>, AuthError> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or(AuthError::InvalidPayload)
            })
            .collect(),
        Some(_) => Err(AuthError::InvalidPayload),
    }
}

fn parse_preview(value: &Value, channel_id: String) -> Result<PreviewInput, AuthError> {
    let object = object(
        value,
        &[
            "action",
            "session_id",
            "target_agent_id",
            "successor_agent_id",
            "work_ids",
            "duty_ids",
            "include_coordinator",
            "handover_ref",
            "reconcile_required",
            "proposal_id",
        ],
    )?;
    let action = text(object, "action")?;
    let successor = optional_text(object, "successor_agent_id")?;
    if successor.is_some() && (action != "leave" || object.contains_key("target_agent_id")) {
        return Err(AuthError::InvalidPayload);
    }
    Ok(PreviewInput {
        channel_id,
        action,
        session_id: optional_text(object, "session_id")?,
        // A departure names its successor in `successor_agent_id`; the
        // transfer actions keep the F-035 `target_agent_id` spelling.
        target_agent_id: successor.or(optional_text(object, "target_agent_id")?),
        work_ids: uuid_list(object, "work_ids")?,
        duty_ids: uuid_list(object, "duty_ids")?,
        include_coordinator: optional_bool(object, "include_coordinator")?,
        handover_ref: optional_text(object, "handover_ref")?,
        reconcile_required: optional_bool(object, "reconcile_required")?,
        proposal_id: optional_text(object, "proposal_id")?,
    })
}

fn parse_apply(value: &Value, channel_id: String) -> Result<ApplyInput, AuthError> {
    let object = object(
        value,
        &[
            "operation_id",
            "preview_id",
            "action",
            "session_id",
            "proposal_id",
            "successor_agent_id",
            "work_ids",
            "duty_ids",
        ],
    )?;
    Ok(ApplyInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        preview_id: text(object, "preview_id")?,
        action: text(object, "action")?,
        session_id: optional_text(object, "session_id")?,
        proposal_id: optional_text(object, "proposal_id")?,
        successor_agent_id: optional_text(object, "successor_agent_id")?,
        work_ids: uuid_list(object, "work_ids")?,
        duty_ids: uuid_list(object, "duty_ids")?,
    })
}

fn parse_duty(value: &Value, channel_id: String) -> Result<DutyInput, AuthError> {
    let object = object(
        value,
        &["operation_id", "name", "holder_agent_id", "session_id"],
    )?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    Ok(DutyInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        name: text(object, "name")?,
        holder_agent_id: optional_text(object, "holder_agent_id")?,
    })
}

fn parse_override(value: &Value, channel_id: String) -> Result<OverrideInput, AuthError> {
    let object = object(
        value,
        &[
            "operation_id",
            "preview_id",
            "reason",
            "confirm",
            "reconcile_required",
            "session_id",
        ],
    )?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    Ok(OverrideInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        preview_id: text(object, "preview_id")?,
        reason: text(object, "reason")?,
        confirm: text(object, "confirm")?,
        reconcile_required: optional_bool(object, "reconcile_required")?,
    })
}

/// `POST /v1/channels/{channel_id}/transitions/preview`.
pub async fn preview(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_preview(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    if input.action == transitions::ACTION_LEAVE {
        let readers = runtime.readers.clone();
        let now = state.clock().now();
        let result = tokio::task::spawn_blocking(move || {
            let connection = readers.get().map_err(|_| AuthError::Internal)?;
            transitions::leave_preview(&connection, &context, &input, now)
        })
        .await;
        return match result {
            Ok(Ok(outcome)) => Json(outcome).into_response(),
            Ok(Err(error)) => error.into_response(),
            Err(_) => AuthError::Internal.into_response(),
        };
    }
    let receiver = match runtime.writer.try_transition_preview(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `POST /v1/channels/{channel_id}/transitions`.
pub async fn apply(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_apply(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let action = input.action.clone();
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_transition_apply(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => {
            let created = matches!(action.as_str(), "offer" | "request")
                && !result.replayed
                && result.state == "pending";
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (status, Json(result)).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `POST /v1/channels/{channel_id}/duties`.
pub async fn create_duty(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_duty(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_duty_create(context, input) {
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
            (status, Json(result)).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `POST /v1/channels/{channel_id}/transitions/override`.
pub async fn override_proposal(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_override(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_coordinator_override(context, input) {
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
            (status, Json(result)).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}
