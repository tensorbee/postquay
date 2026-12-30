//! Lifetimes of the credentials the server issues.

use std::time::Duration;

pub const DEFAULT_ACCESS_TOKEN_TTL_SECONDS: u64 = 900;
/// A connected computer stays connected while it is used at least once in
/// ninety days; every use issues a fresh credential.
pub const DEFAULT_REFRESH_TOKEN_TTL_SECONDS: u64 = 7_776_000;
pub const MAX_ACCESS_TOKEN_TTL_SECONDS: u64 = 86_400;
pub const MAX_REFRESH_TOKEN_TTL_SECONDS: u64 = 31_536_000;

/// Validated credential lifetimes consumed by the server runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthConfig {
    pub access_token_ttl: Duration,
    pub refresh_token_ttl: Duration,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            access_token_ttl: Duration::from_secs(DEFAULT_ACCESS_TOKEN_TTL_SECONDS),
            refresh_token_ttl: Duration::from_secs(DEFAULT_REFRESH_TOKEN_TTL_SECONDS),
        }
    }
}

impl AuthConfig {
    /// Validate configured lifetimes; the error is a message for the operator.
    pub fn validate(
        access_token_ttl_seconds: u64,
        refresh_token_ttl_seconds: u64,
    ) -> Result<Self, &'static str> {
        if access_token_ttl_seconds == 0 || access_token_ttl_seconds > MAX_ACCESS_TOKEN_TTL_SECONDS
        {
            return Err("auth.access_token_ttl_seconds must be between 1 and 86400.");
        }
        if refresh_token_ttl_seconds < access_token_ttl_seconds
            || refresh_token_ttl_seconds > MAX_REFRESH_TOKEN_TTL_SECONDS
        {
            return Err(
                "auth.refresh_token_ttl_seconds must be at least the access token lifetime and at most 31536000.",
            );
        }
        Ok(Self {
            access_token_ttl: Duration::from_secs(access_token_ttl_seconds),
            refresh_token_ttl: Duration::from_secs(refresh_token_ttl_seconds),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_defaults_and_refuses_unusable_lifetimes() {
        let defaults = AuthConfig::validate(
            DEFAULT_ACCESS_TOKEN_TTL_SECONDS,
            DEFAULT_REFRESH_TOKEN_TTL_SECONDS,
        )
        .expect("defaults");
        assert_eq!(defaults, AuthConfig::default());
        for (access, refresh) in [
            (0, 100),
            (
                MAX_ACCESS_TOKEN_TTL_SECONDS + 1,
                MAX_REFRESH_TOKEN_TTL_SECONDS,
            ),
            (900, 899),
            (900, MAX_REFRESH_TOKEN_TTL_SECONDS + 1),
        ] {
            assert!(AuthConfig::validate(access, refresh).is_err());
        }
    }
}
