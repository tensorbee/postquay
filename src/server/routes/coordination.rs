//! Optional channel coordinator routes (F-034).
//!
//! Seven tenant routes: one bounded read and six mutations. The organisation
//! always comes from the token, another organisation's channel is the uniform
//! 404, and caller-supplied identity fields are rejected before any lookup.
//! Every mutation goes through the single writer, which re-checks membership,
//! the open session, the revision and the role lease inside one transaction.
//! Coordination grants no administrative access.

use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::coordination::{
    self, AcknowledgeInput, GrantInput, LeaseInput, PolicyInput, ReleaseInput, RequestInput,
};
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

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

fn integer(object: &serde_json::Map<String, Value>, name: &str) -> Result<i64, AuthError> {
    object
        .get(name)
        .and_then(Value::as_i64)
        .ok_or(AuthError::InvalidPayload)
}

fn parse_request(value: &Value, channel_id: String) -> Result<RequestInput, AuthError> {
    let object = object(value, &["operation_id", "session_id", "revision"])?;
    Ok(RequestInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        session_id: text(object, "session_id")?,
        revision: integer(object, "revision")?,
    })
}

fn parse_release(value: &Value, channel_id: String) -> Result<ReleaseInput, AuthError> {
    let object = object(
        value,
        &[
            "operation_id",
            "session_id",
            "holder_agent_id",
            "revision",
            "lease_id",
            "fencing",
        ],
    )?;
    Ok(ReleaseInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        session_id: text(object, "session_id")?,
        holder_agent_id: text(object, "holder_agent_id")?,
        revision: integer(object, "revision")?,
        lease_id: text(object, "lease_id")?,
        fencing: integer(object, "fencing")?,
    })
}

fn parse_grant(value: &Value, channel_id: String) -> Result<GrantInput, AuthError> {
    let object = object(
        value,
        &["operation_id", "session_id", "target_agent_id", "revision"],
    )?;
    Ok(GrantInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        session_id: text(object, "session_id")?,
        target_agent_id: text(object, "target_agent_id")?,
        revision: integer(object, "revision")?,
    })
}

fn parse_policy(value: &Value, channel_id: String) -> Result<PolicyInput, AuthError> {
    let object = object(value, &["operation_id", "self_request"])?;
    let self_request = integer(object, "self_request")?;
    if !matches!(self_request, 0 | 1) {
        return Err(AuthError::InvalidPayload);
    }
    Ok(PolicyInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        self_request,
    })
}

fn parse_lease(value: &Value, channel_id: String) -> Result<LeaseInput, AuthError> {
    let object = object(
        value,
        &["operation_id", "session_id", "holder_agent_id", "revision"],
    )?;
    Ok(LeaseInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        session_id: text(object, "session_id")?,
        holder_agent_id: text(object, "holder_agent_id")?,
        revision: integer(object, "revision")?,
    })
}

fn parse_acknowledge(value: &Value, channel_id: String) -> Result<AcknowledgeInput, AuthError> {
    let object = object(
        value,
        &["operation_id", "event_id", "revision", "session_id"],
    )?;
    Ok(AcknowledgeInput {
        channel_id,
        operation_id: text(object, "operation_id")?,
        event_id: text(object, "event_id")?,
        revision: integer(object, "revision")?,
        session_id: text(object, "session_id")?,
    })
}

/// `GET /v1/channels/{channel_id}/coordination`: bounded read view.
pub async fn read(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let now = state.clock().now();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        let event_id = query.get("event_id").map(String::as_str);
        // The answer has many parts, and all of them belong to one moment.
        let moment = connection
            .unchecked_transaction()
            .map_err(|_| AuthError::Internal)?;
        coordination::coordination_view_with(&moment, &context, &channel_id, event_id, now)
    })
    .await;
    match result {
        Ok(Ok(view)) => Json(view).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn request(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_request(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_coordinator_request(context, input) {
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
            (
                status,
                Json(json!({
                    "revision": result.revision,
                    "holder_agent_id": result.holder_agent_id,
                    "lease": {
                        "lease_id": result.lease.lease_id,
                        "fencing": result.lease.fencing,
                        "expires_at": result.lease.expires_at,
                    },
                    "event_id": result.event_id,
                    "replayed": result.replayed,
                })),
            )
                .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn release(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_release(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_coordinator_release(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(json!({
            "revision": result.revision,
            "holder_agent_id": result.holder_agent_id,
            "event_id": result.event_id,
            "replayed": result.replayed,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn grant(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_grant(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_coordinator_grant(context, input) {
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
            (
                status,
                Json(json!({
                    "revision": result.revision,
                    "holder_agent_id": result.holder_agent_id,
                    "event_id": result.event_id,
                    "replayed": result.replayed,
                })),
            )
                .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn policy(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_policy(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_coordinator_policy(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(json!({
            "self_request": result.self_request,
            "replayed": result.replayed,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn lease(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_lease(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_coordinator_lease(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(json!({
            "lease_id": result.lease_id,
            "fencing": result.fencing,
            "expires_at": result.expires_at,
            "replayed": result.replayed,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn acknowledge(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_acknowledge(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_coordinator_acknowledge(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(json!({
            "event_id": result.event_id,
            "revision": result.revision,
            "acknowledged_at": result.acknowledged_at,
            "replayed": result.replayed,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers_reject_identity_and_unknown_fields() {
        let channel = uuid::Uuid::new_v4().to_string();
        assert!(
            parse_request(
                &json!({
                    "operation_id": uuid::Uuid::new_v4().to_string(),
                    "session_id": uuid::Uuid::new_v4().to_string(),
                    "revision": 0,
                }),
                channel.clone()
            )
            .is_ok()
        );
        assert_eq!(
            parse_request(
                &json!({
                    "operation_id": uuid::Uuid::new_v4().to_string(),
                    "session_id": uuid::Uuid::new_v4().to_string(),
                    "revision": 0,
                    "agent_id": uuid::Uuid::new_v4().to_string(),
                }),
                channel.clone()
            )
            .unwrap_err(),
            AuthError::InvalidPayload
        );
        assert_eq!(
            parse_policy(
                &json!({"operation_id": uuid::Uuid::new_v4().to_string(), "self_request": 2}),
                channel
            )
            .unwrap_err(),
            AuthError::InvalidPayload
        );
    }
}
