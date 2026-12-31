//! Task memory uses the same tenant extractor and writer as messages.
use crate::server::{
    AppState,
    context::AuthContext,
    error::AuthError,
    http::writer_error_response,
    shared_tasks::{self, Publish, Query as TaskQuery},
};
use axum::{
    Json,
    extract::rejection::{JsonRejection, QueryRejection},
    extract::{Extension, Path, Query, State},
    response::{IntoResponse, Response},
};

pub async fn publish(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Publish>, JsonRejection>,
) -> Response {
    let Ok(Json(input)) = payload else {
        return AuthError::InvalidPayload.into_response();
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_publish_shared_task(
        context,
        channel_id,
        input,
        state.restore_epoch,
    ) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(receipt)) => Json(receipt).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn append(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, task_id)): Path<(String, String)>,
    payload: Result<Json<crate::server::shared_task_updates::Update>, JsonRejection>,
) -> Response {
    let Ok(Json(input)) = payload else {
        return AuthError::InvalidPayload.into_response();
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_append_shared_task(
        context,
        channel_id,
        task_id,
        input,
        state.restore_epoch,
    ) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(mut result)) if result["outcome"] == "stale_revision" => {
            // A brief proposal was saved. Keep its receipt alongside the code
            // the HTTP client needs to distinguish a server decision from a proxy refusal.
            let conflict = AuthError::StaleRevision;
            result["error"] = serde_json::json!({
                "code": conflict.code(),
                "retryable": conflict.retryable(),
                "description": "The shared brief changed. Review the current brief and the saved proposal.",
            });
            (conflict.status(), Json(result)).into_response()
        }
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn manage(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, task_id)): Path<(String, String)>,
    payload: Result<Json<crate::server::shared_task_retention::Request>, JsonRejection>,
) -> Response {
    let Ok(Json(input)) = payload else {
        return AuthError::InvalidPayload.into_response();
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime
        .writer
        .try_manage_shared_task(context, channel_id, task_id, input)
    {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn page(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    query: Result<Query<TaskQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return AuthError::InvalidPayload.into_response();
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let now = state.clock().now();
    match tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        shared_tasks::page(&connection, &context, &channel_id, query, now)
    })
    .await
    {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}
