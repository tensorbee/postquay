//! Bearer access-token extractor and the tenant route guard.
//!
//! `AuthContext` is extracted from `Authorization: Bearer pqa_...`. Only a
//! well-formed opaque token is hashed and looked up; the token itself is never
//! logged or included in an error. Tenant routes are wrapped with
//! `require_session`, so a route classified `Tenant` cannot run without a
//! validated session carrying exactly one organisation. There is no optional
//! tenant context.

use crate::server::AppState;
use crate::server::auth::tokens::{ACCESS_TOKEN_PREFIX, hash_secret, is_well_formed};
use crate::server::auth::{AccessTokenReader, AuthContext};
use crate::server::error::AuthError;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

impl FromRequestParts<AppState> for AuthContext {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let runtime = state
            .auth()
            .ok_or_else(|| AuthError::Internal.into_response())?;

        let header = parts
            .headers
            .get(AUTHORIZATION)
            .ok_or_else(|| AuthError::InvalidToken.into_response())?;
        let value = header
            .to_str()
            .map_err(|_| AuthError::InvalidToken.into_response())?;
        let token = value
            .strip_prefix("Bearer ")
            .map(str::trim)
            .ok_or_else(|| AuthError::InvalidToken.into_response())?;
        if !is_well_formed(token, ACCESS_TOKEN_PREFIX) {
            return Err(AuthError::InvalidToken.into_response());
        }

        let token_hash = hash_secret(token);
        let now = state.clock().now();
        let reader: Arc<dyn AccessTokenReader> = Arc::clone(&runtime.reader);
        let result = tokio::task::spawn_blocking(move || reader.lookup(&token_hash, now))
            .await
            .map_err(|_| AuthError::Internal.into_response())?;

        match result {
            Ok(Some(context)) => Ok(context),
            Ok(None) => Err(AuthError::InvalidToken.into_response()),
            Err(error) => Err(error.into_response()),
        }
    }
}

/// Guard applied to every `Tenant` route. It extracts `AuthContext` and stores
/// it in request extensions for the handler.
pub async fn require_session(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = request.into_parts();
    match AuthContext::from_request_parts(&mut parts, &state).await {
        Ok(context) => {
            request = Request::from_parts(parts, body);
            request.extensions_mut().insert(context);
            next.run(request).await
        }
        Err(rejection) => rejection,
    }
}
