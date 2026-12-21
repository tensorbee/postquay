//! Organisation reads: the authenticated session and the caller's organisation.
//!
//! The organisation always comes from the access token context; there is no
//! route that accepts an organisation ID and no way to read another
//! organisation's data.

use crate::server::context::AuthContext;
use axum::Json;
use axum::extract::Extension;
use axum::response::{IntoResponse, Response};
use serde_json::json;

pub async fn session(Extension(context): Extension<AuthContext>) -> Response {
    Json(json!({
        "account_id": context.account_id,
        "device_id": context.device_id,
        "org": {
            "id": context.org.org_id,
            "name": context.org.name,
            "role": context.org.role.as_str(),
            "kind": context.org.kind.as_str(),
        },
        "expires_at": context.expires_at,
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
