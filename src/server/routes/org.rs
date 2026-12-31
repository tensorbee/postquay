//! Organisation reads: the authenticated session and the caller's organisation.
//!
//! The organisation always comes from the access token context; there is no
//! route that accepts an organisation ID and no way to read another
//! organisation's data. The session response carries the verified account,
//! device and display labels read from the committed rows (F-064).

use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use axum::Json;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use serde_json::json;

pub async fn session(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let readers = runtime.readers.clone();
    let account_id = context.account_id.clone();
    let device_id = context.device_id.clone();
    let identity = tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        let username = crate::server::sessions::account_username(&connection, &account_id)?;
        let hostname = crate::server::sessions::device_hostname(&connection, &device_id)?;
        Ok::<_, AuthError>((username, hostname))
    })
    .await;
    let (username, hostname) = match identity {
        Ok(Ok((username, hostname))) => (
            username.unwrap_or_else(|| "unknown".to_owned()),
            hostname.unwrap_or_else(|| "unknown".to_owned()),
        ),
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return AuthError::Internal.into_response(),
    };
    Json(json!({
        "account_id": context.account_id,
        "username": username,
        "hostname": hostname,
        "device_id": context.device_id,
        "org": {
            "id": context.org.org_id,
            "name": context.org.name,
            "role": context.org.role.as_str(),
            "kind": context.org.kind.as_str(),
        },
        "expires_at": context.expires_at,
        "task_publication_epoch": state.restore_epoch.to_string(),
        "capabilities": [crate::server::shared_tasks::CAPABILITY, "task_memory_updates_v1", "task_memory_retention_v1", crate::server::shared_tasks::CACHE_ANCHOR_CAPABILITY, crate::server::reviews::CAPABILITY],
    }))
    .into_response()
}

pub async fn org(Extension(context): Extension<AuthContext>) -> Response {
    Json(json!({
        "org_id": context.org.org_id,
        "name": context.org.name,
        "role": context.org.role.as_str(),
        "kind": context.org.kind.as_str(),
    }))
    .into_response()
}
