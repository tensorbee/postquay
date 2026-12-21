//! Structured server errors for authentication and credential handling.
//!
//! Descriptions are fixed strings. They never echo a token, secret, code,
//! verifier, state, nonce, header, body or query string.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    InvalidRequest,
    InvalidPayload,
    InvalidToken,
    TokenExpired,
    NonceMismatch,
    IdTokenReplayed,
    RefreshReuse,
    GrantRevoked,
    PayloadTooLarge,
    JwksUnavailable,
    Internal,
}

impl AuthError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidPayload => "invalid_payload",
            Self::InvalidToken => "invalid_token",
            Self::TokenExpired => "token_expired",
            Self::NonceMismatch => "nonce_mismatch",
            Self::IdTokenReplayed => "id_token_replayed",
            Self::RefreshReuse => "refresh_reuse",
            Self::GrantRevoked => "grant_revoked",
            Self::PayloadTooLarge => "payload_too_large",
            Self::JwksUnavailable => "jwks_unavailable",
            Self::Internal => "internal_error",
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::InvalidRequest | Self::InvalidPayload => StatusCode::BAD_REQUEST,
            Self::InvalidToken
            | Self::TokenExpired
            | Self::NonceMismatch
            | Self::IdTokenReplayed
            | Self::RefreshReuse
            | Self::GrantRevoked => StatusCode::UNAUTHORIZED,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::JwksUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::JwksUnavailable)
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::InvalidRequest => "The request is invalid.",
            Self::InvalidPayload => {
                "The request payload is invalid or contains unsupported fields."
            }
            Self::InvalidToken => "The credential is invalid or unknown.",
            Self::TokenExpired => "The credential has expired.",
            Self::NonceMismatch => "The identity token nonce does not match the sign-in request.",
            Self::IdTokenReplayed => "The identity token has already been exchanged.",
            Self::RefreshReuse => {
                "A consumed refresh secret was presented; device credentials were revoked."
            }
            Self::GrantRevoked => "The device credential has been revoked.",
            Self::PayloadTooLarge => "The identity token exceeds the accepted size.",
            Self::JwksUnavailable => {
                "The identity provider keys could not be fetched or were invalid."
            }
            Self::Internal => "The server could not complete the request.",
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        crate::server::http::error_response(
            self.status(),
            self.code(),
            self.retryable(),
            self.description(),
        )
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.description())
    }
}

impl std::error::Error for AuthError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_documented_statuses_and_codes() {
        assert_eq!(AuthError::InvalidRequest.status(), StatusCode::BAD_REQUEST);
        assert_eq!(AuthError::InvalidPayload.status(), StatusCode::BAD_REQUEST);
        assert_eq!(AuthError::InvalidToken.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::TokenExpired.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::NonceMismatch.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            AuthError::IdTokenReplayed.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(AuthError::RefreshReuse.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::GrantRevoked.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            AuthError::PayloadTooLarge.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            AuthError::JwksUnavailable.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            AuthError::Internal.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(AuthError::JwksUnavailable.retryable());
        assert!(!AuthError::InvalidToken.retryable());
    }

    #[test]
    fn descriptions_never_contain_secret_material() {
        for error in [
            AuthError::InvalidRequest,
            AuthError::InvalidPayload,
            AuthError::InvalidToken,
            AuthError::TokenExpired,
            AuthError::NonceMismatch,
            AuthError::IdTokenReplayed,
            AuthError::RefreshReuse,
            AuthError::GrantRevoked,
            AuthError::PayloadTooLarge,
            AuthError::JwksUnavailable,
            AuthError::Internal,
        ] {
            let description = error.description();
            for marker in ["pqa_", "pqr_", "Bearer", "code=", "nonce="] {
                assert!(!description.contains(marker), "{marker}");
            }
        }
    }
}
