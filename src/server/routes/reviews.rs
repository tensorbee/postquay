use crate::server::{
    AppState, context::AuthContext, error::AuthError, http::writer_error_response, reviews,
};
use axum::{
    Json,
    extract::{
        Extension, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    response::{IntoResponse, Response},
};

pub async fn request(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel): Path<String>,
    payload: Result<Json<reviews::Request>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return AuthError::InvalidPayload.into_response();
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_request_review(context, channel, request) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(receipt)) => Json(receipt).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn show(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel): Path<String>,
    query: Result<Query<reviews::Query>, QueryRejection>,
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
        let db = readers.get().map_err(|_| AuthError::Internal)?;
        reviews::show(&db, &context, &channel, query, now)
    })
    .await
    {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}
pub async fn mutate(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel): Path<String>,
    payload: Result<Json<reviews::Mutation>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return AuthError::InvalidPayload.into_response();
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_mutate_review(context, channel, request) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(receipt)) => Json(receipt).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}
