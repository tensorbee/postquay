//! Retention preview and status routes (F-044).
//!
//! The caller's account and device come from `AuthContext`; the body carries
//! only the scope and exactly one time selector. An agent session is refused
//! `operator_forbidden`; caller-supplied identity fields are rejected before
//! any lookup. The route merges the process and filesystem observations the
//! writer cannot see (backup leases) into the preview response.

use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::retention::{HistoryPreviewInput, TrimCancelInput, TrimRequest};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, Query, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::HashMap;

fn parse_preview(value: &Value, channel_id: String) -> Result<HistoryPreviewInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    if object.contains_key("account_id") || object.contains_key("agent_id") {
        return Err(AuthError::InvalidPayload);
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "scope" | "before" | "older_than_seconds"))
    {
        return Err(AuthError::InvalidPayload);
    }
    let scope = object
        .get("scope")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    if scope != "server" {
        return Err(AuthError::InvalidPayload);
    }
    let before = match object.get("before") {
        None => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(AuthError::InvalidPayload),
    };
    let older_than_seconds = object
        .get("older_than_seconds")
        .map(|value| value.as_u64().ok_or(AuthError::InvalidPayload))
        .transpose()?;
    Ok(HistoryPreviewInput {
        channel_id,
        scope,
        before,
        older_than_seconds,
    })
}

/// `POST /v1/admin/channels/{channel_id}/history/preview`.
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
    let readers = runtime.readers.clone();
    let lifecycle = runtime.lifecycle.clone();
    let now = state.clock().now();
    let writer_epoch = runtime.writer.write_epoch();
    let read_context = context.clone();
    let read_input = input.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        crate::server::retention::prepare_preview(
            &connection,
            &read_context,
            &read_input,
            now,
            &lifecycle,
            Some(writer_epoch),
        )
    })
    .await;
    let prepared = match prepared {
        Ok(Ok(crate::server::retention::PreviewPreparation::Empty(mut result))) => {
            merge_backup_observations(&state, &runtime.database, &mut result).await;
            return Json(result).into_response();
        }
        Ok(Ok(crate::server::retention::PreviewPreparation::Ready(prepared))) => Some(*prepared),
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return AuthError::Internal.into_response(),
    };
    let receiver = match runtime
        .writer
        .try_retention_preview(context, input, prepared)
    {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(mut result)) => {
            merge_backup_observations(&state, &runtime.database, &mut result).await;
            Json(result).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// Add the content-free backup lease count to the preview. A server with no
/// backup state reports `unknown` rather than guessing an expiry.
async fn merge_backup_observations(
    state: &AppState,
    database: &std::path::Path,
    result: &mut Value,
) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    let data_dir = database
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let now_seconds = crate::server::sessions::epoch_seconds(state.clock().now());
    let leases = tokio::task::spawn_blocking(move || {
        crate::server::purge::lease_state(&data_dir, now_seconds)
    })
    .await
    .unwrap_or(crate::server::purge::LEASES_UNKNOWN);
    object.insert("held_backups".into(), json!(leases.0));
    object.insert("backup_expiry".into(), Value::Null);
    object.insert("backup_expiry_known".into(), json!(false));
}

fn parse_policy(
    value: &Value,
    channel_id: String,
) -> Result<crate::server::retention::PolicyInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    if object.contains_key("account_id") || object.contains_key("agent_id") {
        return Err(AuthError::InvalidPayload);
    }
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "operation_id"
                | "action"
                | "min_age_seconds"
                | "max_batch_threads"
                | "max_batch_bytes"
                | "interval_seconds"
                | "expires_in_seconds"
                | "confirm"
        )
    }) {
        return Err(AuthError::InvalidPayload);
    }
    let operation_id = object
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    let confirm = object
        .get("confirm")
        .and_then(Value::as_str)
        .ok_or(AuthError::ConfirmationRequired)?
        .to_owned();
    let number = |key: &str| -> Result<Option<i64>, AuthError> {
        match object.get(key) {
            None => Ok(None),
            Some(value) => value.as_i64().map(Some).ok_or(AuthError::InvalidPayload),
        }
    };
    Ok(crate::server::retention::PolicyInput {
        channel_id,
        operation_id,
        action,
        min_age_seconds: number("min_age_seconds")?,
        max_batch_threads: number("max_batch_threads")?,
        max_batch_bytes: number("max_batch_bytes")?,
        interval_seconds: number("interval_seconds")?,
        expires_in_seconds: number("expires_in_seconds")?,
        confirm,
    })
}

/// `POST /v1/admin/channels/{channel_id}/retention/policy` (F-048).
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
    let receiver = match runtime.writer.try_policy_change(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `GET /v1/admin/channels/{channel_id}/retention/policy` (F-048). The estimate
/// is computed by F-044's engine on demand and never mints a ticket.
pub async fn policy_status(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let lifecycle = runtime.lifecycle.clone();
    let now = state.clock().now();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        crate::server::retention::policy_status(&connection, &context, &channel_id, now, &lifecycle)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `GET /v1/channels/{channel_id}/retirements?after_revision=N[&after_message_id=M]`
/// (F-047). A member-only, bounded, content-free feed of retirement records. The
/// secondary `after_message_id` cursor continues inside a revision group that is
/// larger than one page. Another organisation, a revoked membership or an
/// unknown channel is the uniform 404.
pub async fn retirements(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (after_revision, after_message_id) = match parse_retirements_query(&query) {
        Ok(cursor) => cursor,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        crate::server::retention::retirements_feed(
            &connection,
            &context,
            &channel_id,
            after_revision,
            after_message_id.as_deref(),
        )
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

fn parse_retirements_query(
    query: &HashMap<String, String>,
) -> Result<(i64, Option<String>), AuthError> {
    for key in query.keys() {
        if !matches!(key.as_str(), "after_revision" | "after_message_id") {
            return Err(AuthError::InvalidRequest);
        }
    }
    let after_revision = match query.get("after_revision") {
        None => 0,
        Some(value) => {
            let revision: i64 = value.parse().map_err(|_| AuthError::InvalidRequest)?;
            if revision < 0 {
                return Err(AuthError::InvalidRequest);
            }
            revision
        }
    };
    let after_message_id = match query.get("after_message_id") {
        None => None,
        Some(value) => {
            if uuid::Uuid::parse_str(value).is_err() {
                return Err(AuthError::InvalidRequest);
            }
            Some(value.clone())
        }
    };
    Ok((after_revision, after_message_id))
}

/// `GET /v1/admin/channels/{channel_id}/retention`.
pub async fn status(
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
        crate::server::retention::status(&connection, &context, &channel_id)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

fn parse_trim(value: &Value, channel_id: String) -> Result<TrimRequest, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    if object.contains_key("account_id") || object.contains_key("agent_id") {
        return Err(AuthError::InvalidPayload);
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "operation_id" | "preview_id" | "confirm"))
    {
        return Err(AuthError::InvalidPayload);
    }
    let operation_id = object
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    let preview_id = object
        .get("preview_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    let confirm = object
        .get("confirm")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    Ok(TrimRequest {
        channel_id,
        operation_id,
        preview_id,
        confirm,
    })
}

fn parse_cancel(value: &Value, job_id: String) -> Result<TrimCancelInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object.contains_key("session_id") {
        return Err(AuthError::OperatorForbidden);
    }
    if object.contains_key("account_id") || object.contains_key("agent_id") {
        return Err(AuthError::InvalidPayload);
    }
    if object.keys().any(|key| key != "operation_id") {
        return Err(AuthError::InvalidPayload);
    }
    let operation_id = object
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?
        .to_owned();
    Ok(TrimCancelInput {
        job_id,
        operation_id,
    })
}

/// `POST /v1/admin/channels/{channel_id}/history/trim` (F-046).
pub async fn trim(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_trim(&value, channel_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let lifecycle = runtime.lifecycle.clone();
    let now = state.clock().now();
    let writer_epoch = runtime.writer.write_epoch();
    let read_context = context.clone();
    let read_input = input.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        crate::server::retention::prepare_trim_request(
            &connection,
            &read_context,
            &read_input,
            now,
            &lifecycle,
            Some(writer_epoch),
        )
    })
    .await
    .ok()
    .and_then(Result::ok)
    .flatten();
    let receiver = match runtime.writer.try_trim_request(context, input, prepared) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => {
            state.trim_notify().notify_one();
            Json(result).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// `POST /v1/admin/jobs/{job_id}/cancel` (F-046). Trim jobs only; a purge job
/// answers `job_not_cancellable` (S8-R10).
pub async fn cancel(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(job_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_cancel(&value, job_id) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_trim_cancel(context, input) {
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
    use serde_json::json;

    #[test]
    fn parse_preview_rejects_non_string_before_values() {
        let ch = uuid::Uuid::new_v4().to_string();
        for body in [
            json!({"scope": "server", "before": 123, "older_than_seconds": 86400}),
            json!({"scope": "server", "before": true, "older_than_seconds": 86400}),
            json!({"scope": "server", "before": null, "older_than_seconds": 86400}),
        ] {
            assert_eq!(
                parse_preview(&body, ch.clone()).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
        let ok = parse_preview(&json!({"scope": "server", "older_than_seconds": 86400}), ch)
            .expect("valid preview");
        assert_eq!(ok.before, None);
        assert_eq!(ok.older_than_seconds, Some(86400));
    }
}
