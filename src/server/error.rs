//! Structured server errors for authentication, tenancy and credential
//! handling.
//!
//! Descriptions are fixed strings. They never echo a token, secret, code,
//! verifier, state, nonce, header, body or query string. The two organisation
//! resolution errors additionally carry non-secret identity data: the caller's
//! verified issuer and subject, or the eligible organisation IDs and names.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// No active organisation membership could be resolved. The body carries
    /// the caller's verified issuer and subject so an administrator can
    /// pre-provision them.
    OrgMembershipRequired {
        issuer: String,
        subject: String,
    },
    /// Several active memberships exist and the caller did not select one. The
    /// body lists the eligible organisations.
    OrganisationRequired {
        organisations: Vec<(String, String)>,
    },
    /// The device organisation grant was revoked; effective on the next request.
    DeviceRevoked,
    /// The account's organisation membership is disabled or removed.
    AccountDisabled,
    /// An authenticated in-organisation caller lacks the admin role.
    Forbidden,
    /// Uniform cross-organisation or missing-resource response.
    NotFound,
    /// An account ID supplied to an admin operation does not exist.
    AccountNotFound,
    /// The account already has a membership in this organisation.
    MemberExists,
    /// The change would leave the organisation without an active human admin.
    LastAdmin,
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
            Self::OrgMembershipRequired { .. } => "org_membership_required",
            Self::OrganisationRequired { .. } => "organisation_required",
            Self::DeviceRevoked => "device_revoked",
            Self::AccountDisabled => "account_disabled",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::AccountNotFound => "account_not_found",
            Self::MemberExists => "member_exists",
            Self::LastAdmin => "last_admin",
            Self::Internal => "internal_error",
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::InvalidRequest | Self::InvalidPayload | Self::OrganisationRequired { .. } => {
                StatusCode::BAD_REQUEST
            }
            Self::InvalidToken
            | Self::TokenExpired
            | Self::NonceMismatch
            | Self::IdTokenReplayed
            | Self::RefreshReuse
            | Self::GrantRevoked
            | Self::DeviceRevoked => StatusCode::UNAUTHORIZED,
            Self::OrgMembershipRequired { .. } | Self::AccountDisabled | Self::Forbidden => {
                StatusCode::FORBIDDEN
            }
            Self::NotFound | Self::AccountNotFound => StatusCode::NOT_FOUND,
            Self::MemberExists | Self::LastAdmin => StatusCode::CONFLICT,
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
            Self::OrgMembershipRequired { .. } => {
                "The account has no active membership in an organisation; ask an administrator to add it."
            }
            Self::OrganisationRequired { .. } => {
                "The account belongs to several organisations; select one with organisation_id."
            }
            Self::DeviceRevoked => "The device's organisation grant has been revoked.",
            Self::AccountDisabled => {
                "The account's organisation membership is disabled or removed."
            }
            Self::Forbidden => "The caller does not have permission for this operation.",
            Self::NotFound => "The requested resource was not found.",
            Self::AccountNotFound => "The requested account was not found.",
            Self::MemberExists => "The account already belongs to this organisation.",
            Self::LastAdmin => {
                "The change would leave the organisation without an active human administrator."
            }
            Self::Internal => "The server could not complete the request.",
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let mut body = json!({
            "error": {
                "code": self.code(),
                "retryable": self.retryable(),
                "description": self.description(),
            }
        });
        match &self {
            Self::OrgMembershipRequired { issuer, subject } => {
                body["issuer"] = json!(issuer);
                body["subject"] = json!(subject);
            }
            Self::OrganisationRequired { organisations } => {
                body["organisations"] = json!(
                    organisations
                        .iter()
                        .map(|(org_id, name)| json!({"org_id": org_id, "name": name}))
                        .collect::<Vec<_>>()
                );
            }
            _ => {}
        }
        (self.status(), axum::Json(body)).into_response()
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
        assert_eq!(AuthError::DeviceRevoked.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::AccountDisabled.status(), StatusCode::FORBIDDEN);
        assert_eq!(AuthError::Forbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(AuthError::NotFound.status(), StatusCode::NOT_FOUND);
        assert_eq!(AuthError::AccountNotFound.status(), StatusCode::NOT_FOUND);
        assert_eq!(AuthError::MemberExists.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::LastAdmin.status(), StatusCode::CONFLICT);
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
        assert_eq!(
            AuthError::OrgMembershipRequired {
                issuer: "https://id.example.test".to_owned(),
                subject: "subject-1".to_owned(),
            }
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            AuthError::OrganisationRequired {
                organisations: vec![("org".to_owned(), "name".to_owned())],
            }
            .status(),
            StatusCode::BAD_REQUEST
        );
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
            AuthError::OrgMembershipRequired {
                issuer: "https://id.example.test".to_owned(),
                subject: "subject-1".to_owned(),
            },
            AuthError::OrganisationRequired {
                organisations: vec![("org".to_owned(), "name".to_owned())],
            },
            AuthError::DeviceRevoked,
            AuthError::AccountDisabled,
            AuthError::Forbidden,
            AuthError::NotFound,
            AuthError::AccountNotFound,
            AuthError::MemberExists,
            AuthError::LastAdmin,
            AuthError::Internal,
        ] {
            let description = error.description();
            for marker in ["pqa_", "pqr_", "Bearer", "code=", "nonce="] {
                assert!(!description.contains(marker), "{marker}");
            }
        }
    }
}
