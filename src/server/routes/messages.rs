//! Durable message publication and receipt reconciliation (F-023).
//!
//! Every handler takes the `AuthContext` from the tenant extractor. The sender,
//! thread and attribution are derived server-side from committed rows; caller
//! identity fields are rejected before any lookup (F-064 ruling R12). The
//! receipt route returns only the submitting agent's receipt and answers the
//! uniform 404 for another account or organisation.

use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::messages::{self, PublishInput};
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
];

pub async fn publish(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_publish(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_publish_message(context, input) {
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
                    "message_id": result.message_id,
                    "seq": result.seq,
                    "replayed": result.replayed,
                })),
            )
                .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn receipt(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(operation_id): Path<String>,
    axum::extract::Query(scope): axum::extract::Query<messages::ReceiptScope>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        match messages::receipt(&connection, &context, &operation_id, &scope) {
            Ok(receipt) => Ok(Some(Json(json!({
                "operation_id": receipt.operation_id,
                "channel_id": receipt.channel_id,
                "message_id": receipt.message_id,
                "seq": receipt.seq,
                "created_at": receipt.created_at,
            })))),
            // A named sender asks about one message; no other kind of receipt
            // can answer that.
            Err(AuthError::NotFound) if scope.agent_id.is_none() => {
                // F-033/S6-R2: the operation lookup tries the message receipts
                // first, then the caller's account-keyed mutation receipts.
                crate::server::claims::mutation_receipt(
                    &connection,
                    &context,
                    &operation_id,
                    scope.channel_id.as_deref(),
                )
                .map(|receipt| {
                    Some(Json(json!({
                        "operation_id": receipt.operation_id,
                        "channel_id": receipt.channel_id,
                        "kind": receipt.kind,
                        "result": receipt.result,
                        "created_at": receipt.created_at,
                    })))
                })
            }
            Err(error) => Err(error),
        }
    })
    .await;
    match result {
        Ok(Ok(Some(body))) => body.into_response(),
        Ok(Ok(None)) => AuthError::NotFound.into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

fn parse_publish(value: &Value, channel_id: String) -> Result<PublishInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object
        .keys()
        .any(|key| REJECTED_FIELDS.contains(&key.as_str()))
    {
        return Err(AuthError::InvalidPayload);
    }
    let allowed = [
        "message_id",
        "operation_id",
        "generation",
        "session_id",
        "kind",
        "recipient",
        "reply_to",
        "subject",
        "body",
        "requires_response",
        "attachments",
        "evidence",
        "lease_id",
        "fencing",
    ];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }
    let field = |name: &str| -> Result<String, AuthError> {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(AuthError::InvalidPayload)
    };
    let optional = |name: &str| -> Result<Option<String>, AuthError> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(AuthError::InvalidPayload),
        }
    };
    let optional_bool = |name: &str| -> Result<Option<bool>, AuthError> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(AuthError::InvalidPayload),
        }
    };
    let optional_i64 = |name: &str| -> Result<Option<i64>, AuthError> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(value)) => value.as_i64().map(Some).ok_or(AuthError::InvalidPayload),
            Some(_) => Err(AuthError::InvalidPayload),
        }
    };
    let generation = object
        .get("generation")
        .and_then(Value::as_i64)
        .ok_or(AuthError::InvalidPayload)?;
    let attachments = match object.get("attachments") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => crate::server::uploads::parse_attachments(value)?,
    };
    let evidence = match object.get("evidence") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => {
            crate::attachments::parse_evidence(value).map_err(|_| AuthError::InvalidPayload)?
        }
    };
    let input = PublishInput {
        channel_id,
        message_id: field("message_id")?,
        operation_id: field("operation_id")?,
        generation,
        session_id: field("session_id")?,
        kind: field("kind")?,
        recipient: optional("recipient")?,
        reply_to: optional("reply_to")?,
        subject: optional("subject")?.unwrap_or_default(),
        body: field("body")?,
        requires_response: optional_bool("requires_response")?,
        attachments,
        evidence,
        lease_id: optional("lease_id")?,
        fencing: optional_i64("fencing")?,
    };
    messages::validate_input(&input)?;
    Ok(input)
}
