//! Distinct admin lifecycle routes for archive, restore and status (F-040).
//!
//! The caller's account and device come from `AuthContext`; the body carries
//! only the action, operation ID, ticket and typed phrase. An agent session is
//! refused `operator_forbidden`; caller-supplied identity fields are rejected
//! `invalid_payload` before any lookup. A local channel never reaches this
//! server API.

use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::lifecycle::{LifecycleAction, LifecycleInput, PreviewInput};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

fn parse_preview(value: &Value, channel_id: String) -> Result<PreviewInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    if object.contains_key("account_id") || object.contains_key("agent_id") {
        return Err(AuthError::InvalidPayload);
    }
    if object.keys().any(|key| key != "action") {
        return Err(AuthError::InvalidPayload);
    }
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .and_then(LifecycleAction::parse)
        .ok_or(AuthError::InvalidPayload)?;
    Ok(PreviewInput { channel_id, action })
}

fn parse_lifecycle(value: &Value, channel_id: String) -> Result<LifecycleInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    if object.contains_key("account_id") || object.contains_key("agent_id") {
        return Err(AuthError::InvalidPayload);
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "operation_id" | "ticket_id" | "confirm"))
    {
        return Err(AuthError::InvalidPayload);
    }
    let operation_id = object
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    let ticket_id = object
        .get("ticket_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    let confirm = object
        .get("confirm")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    Ok(LifecycleInput {
        channel_id,
        operation_id,
        ticket_id,
        confirm,
    })
}

/// `POST /v1/admin/channels/{channel_id}/preview`.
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
    let receiver = match runtime.writer.try_lifecycle_preview(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `POST /v1/admin/channels/{channel_id}/archive`.
pub async fn archive(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_lifecycle(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_lifecycle_archive(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `POST /v1/admin/channels/{channel_id}/restore`.
pub async fn restore(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_lifecycle(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_lifecycle_restore(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `GET /v1/admin/channels/{channel_id}/lifecycle`.
pub async fn status(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let database = runtime.database.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection =
            crate::server::db::open_reader(&database).map_err(|_| AuthError::Internal)?;
        crate::server::lifecycle::status(&connection, &context, &channel_id)
    })
    .await;
    match result {
        Ok(Ok(status)) => Json(status).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preview_refuses_a_session_and_identity_fields() {
        let channel = "00000000-0000-4000-8000-0000000000c1".to_owned();
        assert_eq!(
            parse_preview(
                &json!({"action": "archive", "session_id": "s"}),
                channel.clone()
            )
            .unwrap_err(),
            AuthError::OperatorForbidden
        );
        for body in [
            json!({"action": "archive", "account_id": "forged"}),
            json!({"action": "archive", "agent_id": "forged"}),
            json!({"action": "destroy"}),
            json!({}),
        ] {
            assert_eq!(
                parse_preview(&body, channel.clone()).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
        let input = parse_preview(&json!({"action": "archive"}), channel).expect("valid");
        assert_eq!(input.action, LifecycleAction::Archive);
    }

    #[test]
    fn lifecycle_refuses_a_session_and_identity_fields() {
        let channel = "00000000-0000-4000-8000-0000000000c1".to_owned();
        assert_eq!(
            parse_lifecycle(
                &json!({
                    "operation_id": "00000000-0000-4000-8000-0000000000f1",
                    "ticket_id": "00000000-0000-4000-8000-0000000000f2",
                    "confirm": "ARCHIVE infra 00000000",
                    "session_id": "s",
                }),
                channel.clone(),
            )
            .unwrap_err(),
            AuthError::OperatorForbidden
        );
        for body in [
            json!({
                "operation_id": "00000000-0000-4000-8000-0000000000f1",
                "ticket_id": "00000000-0000-4000-8000-0000000000f2",
                "confirm": "ARCHIVE infra 00000000",
                "account_id": "forged",
            }),
            json!({"operation_id": "op"}),
            json!({
                "operation_id": "00000000-0000-4000-8000-0000000000f1",
                "ticket_id": "00000000-0000-4000-8000-0000000000f2",
                "confirm": "ARCHIVE infra 00000000",
                "extra": true,
            }),
        ] {
            assert_eq!(
                parse_lifecycle(&body, channel.clone()).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
        let input = parse_lifecycle(
            &json!({
                "operation_id": "00000000-0000-4000-8000-0000000000f1",
                "ticket_id": "00000000-0000-4000-8000-0000000000f2",
                "confirm": "ARCHIVE infra 00000000",
            }),
            channel,
        )
        .expect("valid");
        assert_eq!(input.confirm, "ARCHIVE infra 00000000");
    }
}
