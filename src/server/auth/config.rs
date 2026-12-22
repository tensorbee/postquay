//! Validated OIDC configuration for the server.
//!
//! This is a public PKCE client: there is no client secret. The issuer must be
//! https unless it is a loopback development issuer with an explicit opt-in.
//! Discovery is fetched from `<issuer>/.well-known/openid-configuration` and
//! its `issuer` must equal this value exactly.

use std::fmt;
use std::time::Duration;
use url::Url;

pub const DEFAULT_ACCESS_TOKEN_TTL_SECONDS: u64 = 900;
pub const DEFAULT_REFRESH_TOKEN_TTL_SECONDS: u64 = 2_592_000;
pub const DEFAULT_JWKS_CACHE_SECONDS: u64 = 300;
pub const DEFAULT_CLOCK_SKEW_SECONDS: u64 = 60;
pub const MAX_ACCESS_TOKEN_TTL_SECONDS: u64 = 86_400;
pub const MAX_REFRESH_TOKEN_TTL_SECONDS: u64 = 31_536_000;
pub const MAX_JWKS_CACHE_SECONDS: u64 = 86_400;
pub const MAX_CLOCK_SKEW_SECONDS: u64 = 300;
pub const MAX_CLIENT_ID_LENGTH: usize = 256;
pub const MAX_SCOPE_LENGTH: usize = 64;
pub const MAX_SCOPES: usize = 16;

#[derive(Debug)]
pub enum AuthConfigError {
    Invalid(&'static str),
}

impl AuthConfigError {
    #[allow(dead_code)] // Read by configuration tests; the server maps to ConfigError.
    pub fn code(&self) -> &'static str {
        "invalid_config"
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Invalid(message) => message,
        }
    }
}

impl fmt::Display for AuthConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.description())
    }
}

impl std::error::Error for AuthConfigError {}

/// Validated auth settings consumed by the server runtime.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub issuer: String,
    pub client_id: String,
    pub scopes: Vec<String>,
    pub device_code: bool,
    pub access_token_ttl: Duration,
    pub refresh_token_ttl: Duration,
    pub jwks_cache: Duration,
    pub clock_skew: Duration,
}

impl AuthConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn validate(
        issuer: &str,
        client_id: &str,
        scopes: &[String],
        device_code: bool,
        access_token_ttl_seconds: u64,
        refresh_token_ttl_seconds: u64,
        jwks_cache_seconds: u64,
        clock_skew_seconds: u64,
        allow_loopback_issuer: bool,
    ) -> Result<Self, AuthConfigError> {
        let issuer = normalise_issuer(issuer, allow_loopback_issuer)?;

        let client_id = client_id.trim();
        if client_id.is_empty()
            || client_id.len() > MAX_CLIENT_ID_LENGTH
            || client_id.chars().any(char::is_control)
        {
            return Err(AuthConfigError::Invalid(
                "auth.client_id must be between 1 and 256 characters without control characters.",
            ));
        }

        if scopes.is_empty() || scopes.len() > MAX_SCOPES {
            return Err(AuthConfigError::Invalid(
                "auth.scopes must contain between 1 and 16 scopes.",
            ));
        }
        for scope in scopes {
            if scope.is_empty()
                || scope.len() > MAX_SCOPE_LENGTH
                || scope.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(AuthConfigError::Invalid(
                    "auth.scopes must be short tokens without whitespace or controls.",
                ));
            }
        }
        if !scopes.iter().any(|scope| scope == "openid") {
            return Err(AuthConfigError::Invalid("auth.scopes must include openid."));
        }

        if access_token_ttl_seconds == 0 || access_token_ttl_seconds > MAX_ACCESS_TOKEN_TTL_SECONDS
        {
            return Err(AuthConfigError::Invalid(
                "auth.access_token_ttl_seconds must be between 1 and 86400.",
            ));
        }
        if refresh_token_ttl_seconds < access_token_ttl_seconds
            || refresh_token_ttl_seconds > MAX_REFRESH_TOKEN_TTL_SECONDS
        {
            return Err(AuthConfigError::Invalid(
                "auth.refresh_token_ttl_seconds must be at least the access token lifetime and at most 31536000.",
            ));
        }
        if jwks_cache_seconds == 0 || jwks_cache_seconds > MAX_JWKS_CACHE_SECONDS {
            return Err(AuthConfigError::Invalid(
                "auth.jwks_cache_seconds must be between 1 and 86400.",
            ));
        }
        if clock_skew_seconds > MAX_CLOCK_SKEW_SECONDS {
            return Err(AuthConfigError::Invalid(
                "auth.clock_skew_seconds must be at most 300.",
            ));
        }

        Ok(Self {
            issuer,
            client_id: client_id.to_owned(),
            scopes: scopes.to_vec(),
            device_code,
            access_token_ttl: Duration::from_secs(access_token_ttl_seconds),
            refresh_token_ttl: Duration::from_secs(refresh_token_ttl_seconds),
            jwks_cache: Duration::from_secs(jwks_cache_seconds),
            clock_skew: Duration::from_secs(clock_skew_seconds),
        })
    }

    #[allow(dead_code)] // Used by configuration tests and later client display.
    pub fn scope_string(&self) -> String {
        self.scopes.join(" ")
    }
}

/// Validate and normalise the issuer URL. A trailing slash is removed so
/// discovery paths and exact comparison are stable. Loopback http issuers are
/// accepted only with the explicit development opt-in.
pub fn normalise_issuer(
    issuer: &str,
    allow_loopback_issuer: bool,
) -> Result<String, AuthConfigError> {
    let issuer = issuer.trim();
    if issuer.is_empty() {
        return Err(AuthConfigError::Invalid(
            "auth.issuer is required and must be an absolute URL.",
        ));
    }
    let url = Url::parse(issuer).map_err(|_| {
        AuthConfigError::Invalid("auth.issuer must be an absolute http or https URL.")
    })?;
    if !url.has_host() {
        return Err(AuthConfigError::Invalid("auth.issuer must include a host."));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(AuthConfigError::Invalid(
            "auth.issuer must not include a query or fragment.",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AuthConfigError::Invalid(
            "auth.issuer must not include credentials.",
        ));
    }
    match url.scheme() {
        "https" => {}
        "http" => {
            if !allow_loopback_issuer || !host_is_loopback(url.host_str()) {
                return Err(AuthConfigError::Invalid(
                    "auth.issuer must use https except a loopback issuer with allow_loopback_issuer = true.",
                ));
            }
        }
        _ => {
            return Err(AuthConfigError::Invalid(
                "auth.issuer must use http or https.",
            ));
        }
    }
    let mut text = url.to_string();
    while text.ends_with('/') {
        text.pop();
    }
    Ok(text)
}

pub(crate) fn host_is_loopback(host: Option<&str>) -> bool {
    match host {
        Some(host) => {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes() -> Vec<String> {
        vec!["openid".to_owned(), "profile".to_owned()]
    }

    fn validate(issuer: &str, allow_loopback: bool) -> Result<AuthConfig, AuthConfigError> {
        AuthConfig::validate(
            issuer,
            "postquay-client",
            &scopes(),
            false,
            DEFAULT_ACCESS_TOKEN_TTL_SECONDS,
            DEFAULT_REFRESH_TOKEN_TTL_SECONDS,
            DEFAULT_JWKS_CACHE_SECONDS,
            DEFAULT_CLOCK_SKEW_SECONDS,
            allow_loopback,
        )
    }

    #[test]
    fn accepts_an_https_issuer_and_normalises_the_trailing_slash() {
        let config = validate("https://id.example.test/", false).expect("valid");
        assert_eq!(config.issuer, "https://id.example.test");
        assert_eq!(config.client_id, "postquay-client");
        assert_eq!(config.scope_string(), "openid profile");
        assert_eq!(config.access_token_ttl, Duration::from_secs(900));
        assert_eq!(config.refresh_token_ttl, Duration::from_secs(2_592_000));
        assert_eq!(config.clock_skew, Duration::from_secs(60));
    }

    #[test]
    fn accepts_a_loopback_http_issuer_only_with_the_opt_in() {
        for issuer in [
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "http://localhost:8080",
        ] {
            assert!(
                validate(issuer, true).is_ok(),
                "loopback issuer {issuer} should be accepted"
            );
            let error = validate(issuer, false).expect_err("refused without opt-in");
            assert_eq!(error.code(), "invalid_config");
        }
    }

    #[test]
    fn refuses_non_loopback_http_and_non_url_issuers() {
        for issuer in [
            "http://id.example.test",
            "http://10.0.0.1:8080",
            "id.example.test",
            "ftp://id.example.test",
            "",
        ] {
            let error = validate(issuer, true).expect_err("refused");
            assert_eq!(error.code(), "invalid_config", "{issuer}");
        }
    }

    #[test]
    fn accepts_an_issuer_with_a_path_and_refuses_credentials() {
        let config = validate("https://id.example.test/realms/main", false).expect("issuer path");
        assert_eq!(config.issuer, "https://id.example.test/realms/main");
        assert!(
            validate("https://user:secret@id.example.test", false).is_err(),
            "issuer credentials must be refused"
        );
    }

    #[test]
    fn refuses_a_client_id_with_control_characters() {
        let result = AuthConfig::validate(
            "https://id.example.test",
            "client\nid",
            &scopes(),
            false,
            DEFAULT_ACCESS_TOKEN_TTL_SECONDS,
            DEFAULT_REFRESH_TOKEN_TTL_SECONDS,
            DEFAULT_JWKS_CACHE_SECONDS,
            DEFAULT_CLOCK_SKEW_SECONDS,
            false,
        );
        assert!(result.is_err());
    }

    #[test]
    fn refuses_issuers_with_a_query_or_fragment() {
        for issuer in [
            "https://id.example.test?x=1",
            "https://id.example.test#fragment",
        ] {
            assert!(validate(issuer, false).is_err(), "{issuer}");
        }
    }

    #[test]
    fn refuses_out_of_range_lifetimes_and_skew() {
        let cases: &[(u64, u64, u64, u64)] = &[
            (0, 2_592_000, 300, 60),
            (86_401, 86_401, 300, 60),
            (900, 899, 300, 60),
            (900, 31_536_001, 300, 60),
            (900, 2_592_000, 0, 60),
            (900, 2_592_000, 86_401, 60),
            (900, 2_592_000, 300, 301),
        ];
        for (access, refresh, cache, skew) in cases {
            let result = AuthConfig::validate(
                "https://id.example.test",
                "client",
                &scopes(),
                false,
                *access,
                *refresh,
                *cache,
                *skew,
                false,
            );
            assert!(result.is_err(), "case {access}/{refresh}/{cache}/{skew}");
        }
    }

    #[test]
    fn refuses_scopes_without_openid_or_with_whitespace() {
        let result = AuthConfig::validate(
            "https://id.example.test",
            "client",
            &["profile".to_owned()],
            false,
            900,
            2_592_000,
            300,
            60,
            false,
        );
        assert!(result.is_err());

        let result = AuthConfig::validate(
            "https://id.example.test",
            "client",
            &["openid".to_owned(), "bad scope".to_owned()],
            false,
            900,
            2_592_000,
            300,
            60,
            false,
        );
        assert!(result.is_err());
    }

    #[test]
    fn refuses_an_empty_or_oversized_client_id() {
        for client in ["", "   "] {
            assert!(
                AuthConfig::validate(
                    "https://id.example.test",
                    client,
                    &scopes(),
                    false,
                    900,
                    2_592_000,
                    300,
                    60,
                    false
                )
                .is_err()
            );
        }
        let long = "x".repeat(MAX_CLIENT_ID_LENGTH + 1);
        assert!(
            AuthConfig::validate(
                "https://id.example.test",
                &long,
                &scopes(),
                false,
                900,
                2_592_000,
                300,
                60,
                false
            )
            .is_err()
        );
    }
}
