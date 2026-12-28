//! Exclusive work claim, lease, effect and resolution routes (F-033).
//!
//! Every handler takes the `AuthContext` from the tenant extractor and the
//! writer re-checks organisation membership, channel membership and the open
//! agent session inside one transaction. Caller identity fields are rejected
//! before any lookup. The lease and effect identifiers come from the path; the
//! body carries only the documented fields.

use crate::server::AppState;
use crate::server::claims::{
    self, ClaimInput, EffectRecordInput, EffectResolveInput, ReleaseInput, RenewInput,
};
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// Caller-supplied identity and derived fields that the server never accepts.
const REJECTED_FIELDS: &[&str] = &[
    "sender",
    "from",
    "username",
    "hostname",
    "device_id",
    "account_id",
    "agent_id",
    "agent_name",
    "thread_id",
    "org_id",
    "role",
    "holder_agent_id",
    "expires_at",
    "replayed",
];

fn object<'a>(
    value: &'a Value,
    allowed: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object
        .keys()
        .any(|key| REJECTED_FIELDS.contains(&key.as_str()) || !allowed.contains(&key.as_str()))
    {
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

pub async fn claim(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, message_id)): Path<(String, String)>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_claim(&value, channel_id, message_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_claim(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => {
            let status = if result.replayed || result.existing {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            (
                status,
                Json(json!({
                    "lease_id": result.lease_id,
                    "fencing": result.fencing,
                    "message_id": result.message_id,
                    "holder_agent_id": result.holder_agent_id,
                    "expires_at": result.expires_at,
                    "replayed": result.replayed,
                })),
            )
                .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn renew(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, lease_id)): Path<(String, String)>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_renew(&value, channel_id, lease_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_renew_lease(context, input) {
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

pub async fn release(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, lease_id)): Path<(String, String)>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_release(&value, channel_id, lease_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_release_lease(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(json!({
            "lease_id": result.lease_id,
            "fencing": result.fencing,
            "state": result.state,
            "replayed": result.replayed,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn record_effect(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, lease_id)): Path<(String, String)>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_effect_record(&value, channel_id, lease_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_record_effect(context, input) {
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
                    "effect_id": result.effect_id,
                    "phase": result.phase,
                    "recorded_at": result.recorded_at,
                    "replayed": result.replayed,
                })),
            )
                .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn resolve_effect(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, effect_id)): Path<(String, String)>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_effect_resolve(&value, channel_id, effect_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_resolve_effect(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(json!({
            "effect_id": result.effect_id,
            "resolution": result.resolution,
            "resolved_at": result.resolved_at,
            "replayed": result.replayed,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

fn parse_claim(
    value: &Value,
    channel_id: String,
    message_id: String,
) -> Result<ClaimInput, AuthError> {
    let object = object(value, &["operation_id", "session_id", "generation"])?;
    let input = ClaimInput {
        channel_id,
        message_id,
        operation_id: text(object, "operation_id")?,
        session_id: text(object, "session_id")?,
        generation: integer(object, "generation")?,
    };
    claims::validate_claim_input(&input)?;
    Ok(input)
}

fn parse_renew(
    value: &Value,
    channel_id: String,
    lease_id: String,
) -> Result<RenewInput, AuthError> {
    let object = object(value, &["operation_id", "session_id", "fencing"])?;
    let input = RenewInput {
        channel_id,
        lease_id,
        operation_id: text(object, "operation_id")?,
        session_id: text(object, "session_id")?,
        fencing: integer(object, "fencing")?,
    };
    claims::validate_renew_input(&input)?;
    Ok(input)
}

fn parse_release(
    value: &Value,
    channel_id: String,
    lease_id: String,
) -> Result<ReleaseInput, AuthError> {
    let object = object(value, &["operation_id", "session_id", "fencing"])?;
    let input = ReleaseInput {
        channel_id,
        lease_id,
        operation_id: text(object, "operation_id")?,
        session_id: text(object, "session_id")?,
        fencing: integer(object, "fencing")?,
    };
    claims::validate_release_input(&input)?;
    Ok(input)
}

fn parse_effect_record(
    value: &Value,
    channel_id: String,
    lease_id: String,
) -> Result<EffectRecordInput, AuthError> {
    let object = object(
        value,
        &[
            "operation_id",
            "session_id",
            "fencing",
            "effect_id",
            "effect_ref",
            "phase",
        ],
    )?;
    let input = EffectRecordInput {
        channel_id,
        lease_id,
        operation_id: text(object, "operation_id")?,
        session_id: text(object, "session_id")?,
        fencing: integer(object, "fencing")?,
        effect_id: text(object, "effect_id")?,
        effect_ref: text(object, "effect_ref")?,
        phase: text(object, "phase")?,
    };
    claims::validate_effect_record_input(&input)?;
    Ok(input)
}

fn parse_effect_resolve(
    value: &Value,
    channel_id: String,
    effect_id: String,
) -> Result<EffectResolveInput, AuthError> {
    let object = object(value, &["operation_id", "resolution", "agent_id"])?;
    let agent_id = match object.get("agent_id") {
        None => None,
        Some(_) => Some(text(object, "agent_id")?),
    };
    let input = EffectResolveInput {
        channel_id,
        effect_id,
        operation_id: text(object, "operation_id")?,
        resolution: text(object, "resolution")?,
        agent_id,
    };
    claims::validate_effect_resolve_input(&input)?;
    Ok(input)
}
