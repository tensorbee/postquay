//! OIDC discovery and JWKS retrieval with a bounded cache.
//!
//! Discovery is fetched from `<issuer>/.well-known/openid-configuration`; the
//! discovered `issuer` must equal the configured issuer exactly. Keys are
//! fetched from the discovered `jwks_uri` and cached for a bounded interval.
//! An unknown `kid` triggers at most two refetches per validation. Every fetch
//! has a 10 second timeout and a 1 MiB cap. A fetch failure is reported as
//! `jwks_unavailable` (503); an unverified token is never accepted.

use crate::server::Clock;
use crate::server::error::AuthError;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyAlgorithm};
use serde::Deserialize;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

pub const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
pub const MAX_KEY_REFETCHES: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchError {
    Transport,
    Status,
    TooLarge,
}

impl FetchError {
    fn to_auth(self) -> AuthError {
        match self {
            Self::Transport | Self::Status | Self::TooLarge => AuthError::JwksUnavailable,
        }
    }
}

/// Network boundary for discovery and JWKS. Production uses `UreqFetcher`;
/// tests inject a deterministic fetcher so no external network is required.
pub trait OidcFetcher: Send + Sync {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError>;
}

pub struct UreqFetcher {
    agent: ureq::Agent,
}

impl UreqFetcher {
    pub fn new() -> Self {
        // Discovery and key documents must be fetched from the validated URL;
        // do not follow a redirect to an unvalidated endpoint.
        let agent = ureq::AgentBuilder::new()
            .timeout(FETCH_TIMEOUT)
            .redirects(0)
            .build();
        Self { agent }
    }
}

impl Default for UreqFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl OidcFetcher for UreqFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        let response = self.agent.get(url).call().map_err(|error| match error {
            ureq::Error::Status(_, _) => FetchError::Status,
            ureq::Error::Transport(_) => FetchError::Transport,
        })?;
        if response.status() != 200 {
            return Err(FetchError::Status);
        }
        let mut buffer = Vec::new();
        let limit = (MAX_DOCUMENT_BYTES + 1) as u64;
        response
            .into_reader()
            .take(limit)
            .read_to_end(&mut buffer)
            .map_err(|_| FetchError::Transport)?;
        if buffer.len() > MAX_DOCUMENT_BYTES {
            return Err(FetchError::TooLarge);
        }
        Ok(buffer)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Discovery {
    pub issuer: String,
    pub jwks_uri: String,
}

#[derive(Debug, Clone)]
struct Cached<T> {
    value: T,
    fetched_at: SystemTime,
}

#[derive(Default)]
struct CacheState {
    discovery: Option<Cached<Discovery>>,
    keys: Option<Cached<JwkSet>>,
}

/// Bounded cache for one configured issuer.
pub struct JwksCache {
    fetcher: Arc<dyn OidcFetcher>,
    clock: Arc<dyn Clock>,
    cache_for: Duration,
    state: Mutex<CacheState>,
}

impl JwksCache {
    pub fn new(fetcher: Arc<dyn OidcFetcher>, clock: Arc<dyn Clock>, cache_for: Duration) -> Self {
        Self {
            fetcher,
            clock,
            cache_for,
            state: Mutex::new(CacheState::default()),
        }
    }

    /// Return the discovery document, refetching when the cache is stale.
    pub fn discovery(&self, issuer: &str) -> Result<Discovery, AuthError> {
        let now = self.clock.now();
        {
            let state = self.state.lock().map_err(|_| AuthError::Internal)?;
            if let Some(cached) = &state.discovery
                && cached.value.issuer == issuer
                && is_fresh(cached.fetched_at, now, self.cache_for)
            {
                return Ok(cached.value.clone());
            }
        }

        let url = format!("{issuer}/.well-known/openid-configuration");
        let body = self.fetcher.fetch(&url).map_err(FetchError::to_auth)?;
        let discovery: Discovery =
            serde_json::from_slice(&body).map_err(|_| AuthError::JwksUnavailable)?;
        if discovery.issuer != issuer {
            return Err(AuthError::JwksUnavailable);
        }
        // A discovery document is trusted only for the configured issuer, but
        // its key endpoint is still constrained to https or loopback http so
        // a compromised document cannot turn the server into an SSRF client.
        if !endpoint_is_secure(&discovery.jwks_uri) {
            return Err(AuthError::JwksUnavailable);
        }

        let mut state = self.state.lock().map_err(|_| AuthError::Internal)?;
        state.discovery = Some(Cached {
            value: discovery.clone(),
            fetched_at: now,
        });
        Ok(discovery)
    }

    /// Return the JWK set, refetching when the cache is stale.
    pub fn keys(&self, issuer: &str) -> Result<JwkSet, AuthError> {
        let now = self.clock.now();
        {
            let state = self.state.lock().map_err(|_| AuthError::Internal)?;
            if let Some(cached) = &state.keys
                && is_fresh(cached.fetched_at, now, self.cache_for)
            {
                return Ok(cached.value.clone());
            }
        }
        self.fetch_keys(issuer)
    }

    /// Find a signing key by `kid`, refetching at most twice on an unknown kid.
    pub fn key_for(&self, issuer: &str, kid: &str) -> Result<Jwk, AuthError> {
        if let Some(key) = find_signing_key(&self.keys(issuer)?, kid) {
            return Ok(key);
        }
        for _ in 0..MAX_KEY_REFETCHES {
            let keys = self.fetch_keys(issuer)?;
            if let Some(key) = find_signing_key(&keys, kid) {
                return Ok(key);
            }
        }
        Err(AuthError::InvalidToken)
    }

    fn fetch_keys(&self, issuer: &str) -> Result<JwkSet, AuthError> {
        let discovery = self.discovery(issuer)?;
        let body = self
            .fetcher
            .fetch(&discovery.jwks_uri)
            .map_err(FetchError::to_auth)?;
        let keys: JwkSet = serde_json::from_slice(&body).map_err(|_| AuthError::JwksUnavailable)?;
        if keys.keys.is_empty() {
            return Err(AuthError::JwksUnavailable);
        }
        let now = self.clock.now();
        let mut state = self.state.lock().map_err(|_| AuthError::Internal)?;
        state.keys = Some(Cached {
            value: keys.clone(),
            fetched_at: now,
        });
        Ok(keys)
    }
}

fn is_fresh(fetched_at: SystemTime, now: SystemTime, cache_for: Duration) -> bool {
    match now.duration_since(fetched_at) {
        Ok(age) => age < cache_for,
        Err(_) => false,
    }
}

/// Key endpoints must use https, or loopback http for development, and must
/// not carry credentials or a fragment.
fn endpoint_is_secure(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(endpoint) else {
        return false;
    };
    if !url.has_host() || url.fragment().is_some() {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => true,
        "http" => crate::server::auth::config::host_is_loopback(url.host_str()),
        _ => false,
    }
}

/// Only ES256 keys on curve P-256 may verify an identity token.
pub fn find_signing_key(keys: &JwkSet, kid: &str) -> Option<Jwk> {
    keys.keys
        .iter()
        .find(|jwk| {
            jwk.common.key_id.as_deref() == Some(kid)
                && jwk.common.key_algorithm == Some(KeyAlgorithm::ES256)
                && matches!(
                    &jwk.algorithm,
                    AlgorithmParameters::EllipticCurve(params)
                        if params.curve == EllipticCurve::P256
                )
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::FixedClock;
    use jsonwebtoken::jwk::CommonParameters;
    use std::collections::HashMap;

    fn jwk(kid: &str, alg: KeyAlgorithm) -> Jwk {
        Jwk {
            common: CommonParameters {
                key_id: Some(kid.to_owned()),
                key_algorithm: Some(alg),
                ..CommonParameters::default()
            },
            algorithm: AlgorithmParameters::EllipticCurve(
                jsonwebtoken::jwk::EllipticCurveKeyParameters {
                    key_type: jsonwebtoken::jwk::EllipticCurveKeyType::EC,
                    curve: EllipticCurve::P256,
                    x: "c2t5".to_owned(),
                    y: "c2t5".to_owned(),
                },
            ),
        }
    }

    fn jwks_json(kids: &[&str]) -> Vec<u8> {
        let keys: Vec<Jwk> = kids
            .iter()
            .map(|kid| jwk(kid, KeyAlgorithm::ES256))
            .collect();
        serde_json::to_vec(&JwkSet { keys }).expect("jwks json")
    }

    #[derive(Default)]
    struct FakeFetcher {
        documents: Mutex<HashMap<String, Vec<u8>>>,
        calls: Mutex<Vec<String>>,
        failing: Mutex<bool>,
    }

    impl FakeFetcher {
        fn with(self, url: &str, body: Vec<u8>) -> Self {
            self.documents
                .lock()
                .expect("documents")
                .insert(url.to_owned(), body);
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("calls").clone()
        }

        fn set_failing(&self, failing: bool) {
            *self.failing.lock().expect("failing") = failing;
        }
    }

    impl OidcFetcher for FakeFetcher {
        fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError> {
            self.calls.lock().expect("calls").push(url.to_owned());
            if *self.failing.lock().expect("failing") {
                return Err(FetchError::Transport);
            }
            self.documents
                .lock()
                .expect("documents")
                .get(url)
                .cloned()
                .ok_or(FetchError::Status)
        }
    }

    const ISSUER: &str = "https://id.example.test";

    fn cache(fetcher: Arc<FakeFetcher>, clock: Arc<FixedClock>, seconds: u64) -> JwksCache {
        JwksCache::new(fetcher, clock, Duration::from_secs(seconds))
    }

    fn discovery_body(issuer: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "issuer": issuer,
            "jwks_uri": format!("{ISSUER}/jwks"),
        }))
        .expect("discovery")
    }

    fn populated() -> (Arc<FakeFetcher>, Arc<FixedClock>) {
        let fetcher = Arc::new(
            FakeFetcher::default()
                .with(
                    &format!("{ISSUER}/.well-known/openid-configuration"),
                    discovery_body(ISSUER),
                )
                .with(&format!("{ISSUER}/jwks"), jwks_json(&["key-1"])),
        );
        (fetcher, Arc::new(FixedClock::at(1_000)))
    }

    #[test]
    fn requires_the_discovered_issuer_to_match_exactly() {
        let fetcher = Arc::new(
            FakeFetcher::default()
                .with(
                    &format!("{ISSUER}/.well-known/openid-configuration"),
                    discovery_body("https://id.example.test/"),
                )
                .with(&format!("{ISSUER}/jwks"), jwks_json(&["key-1"])),
        );
        let clock = Arc::new(FixedClock::at(1_000));
        let cache = cache(fetcher, clock, 300);
        assert_eq!(
            cache.discovery(ISSUER).unwrap_err(),
            AuthError::JwksUnavailable
        );
        assert_eq!(cache.keys(ISSUER).unwrap_err(), AuthError::JwksUnavailable);
    }

    #[test]
    fn refuses_an_insecure_jwks_endpoint() {
        let fetcher = Arc::new(
            FakeFetcher::default()
                .with(
                    &format!("{ISSUER}/.well-known/openid-configuration"),
                    serde_json::to_vec(&serde_json::json!({
                        "issuer": ISSUER,
                        "jwks_uri": "http://id.example.test/jwks",
                    }))
                    .expect("discovery"),
                )
                .with(&format!("{ISSUER}/jwks"), jwks_json(&["key-1"])),
        );
        let clock = Arc::new(FixedClock::at(1_000));
        let cache = cache(fetcher, clock, 300);
        assert_eq!(
            cache.discovery(ISSUER).unwrap_err(),
            AuthError::JwksUnavailable
        );
    }

    #[test]
    fn key_endpoints_must_be_secure() {
        assert!(endpoint_is_secure("https://id.example.test/jwks"));
        assert!(endpoint_is_secure("http://127.0.0.1:8080/jwks"));
        assert!(endpoint_is_secure("http://[::1]:8080/jwks"));
        assert!(endpoint_is_secure("http://localhost:8080/jwks"));
        assert!(!endpoint_is_secure("http://id.example.test/jwks"));
        assert!(!endpoint_is_secure(
            "https://user:secret@id.example.test/jwks"
        ));
        assert!(!endpoint_is_secure("https://id.example.test/jwks#fragment"));
        assert!(!endpoint_is_secure("ftp://id.example.test/jwks"));
        assert!(!endpoint_is_secure("not a url"));
    }

    #[test]
    fn caches_discovery_and_keys_until_the_interval_expires() {
        let (fetcher, clock) = populated();
        let cache = cache(Arc::clone(&fetcher), clock, 300);
        cache.discovery(ISSUER).expect("discovery");
        cache.keys(ISSUER).expect("keys");
        let calls = fetcher.calls();
        assert_eq!(calls.len(), 2);
        cache.discovery(ISSUER).expect("cached discovery");
        cache.keys(ISSUER).expect("cached keys");
        assert_eq!(fetcher.calls().len(), 2);
    }

    #[test]
    fn refetches_on_an_unknown_kid_at_most_twice() {
        let (fetcher, clock) = populated();
        let cache = cache(Arc::clone(&fetcher), clock, 300);
        cache.keys(ISSUER).expect("initial keys");
        let before = fetcher.calls().len();

        let error = cache.key_for(ISSUER, "unknown-kid").expect_err("unknown");
        assert_eq!(error, AuthError::InvalidToken);
        let after = fetcher.calls().len();
        assert_eq!(after - before, 2, "one initial lookup plus two refetches");

        cache.key_for(ISSUER, "key-1").expect("known key");
    }

    #[test]
    fn a_fetch_failure_is_a_retryable_jwks_unavailable() {
        let (fetcher, clock) = populated();
        let cache = cache(Arc::clone(&fetcher), clock, 300);
        cache.discovery(ISSUER).expect("discovery");
        fetcher.set_failing(true);
        let error = cache.keys(ISSUER).expect_err("failed fetch");
        assert_eq!(error, AuthError::JwksUnavailable);
        assert!(error.retryable());
    }

    #[test]
    fn refuses_keys_that_are_not_es256_or_p256() {
        let fetcher = Arc::new(
            FakeFetcher::default()
                .with(
                    &format!("{ISSUER}/.well-known/openid-configuration"),
                    discovery_body(ISSUER),
                )
                .with(&format!("{ISSUER}/jwks"), jwks_json(&["key-1"])),
        );
        let clock = Arc::new(FixedClock::at(1_000));
        let cache = cache(fetcher, clock, 300);
        let keys = cache.keys(ISSUER).expect("keys");
        assert!(find_signing_key(&keys, "key-1").is_some());

        let octet_key = Jwk {
            common: CommonParameters {
                key_id: Some("hmac".to_owned()),
                key_algorithm: Some(KeyAlgorithm::ES256),
                ..CommonParameters::default()
            },
            algorithm: AlgorithmParameters::OctetKey(jsonwebtoken::jwk::OctetKeyParameters {
                key_type: jsonwebtoken::jwk::OctetKeyType::Octet,
                value: "c2t5".to_owned(),
            }),
        };
        let set = JwkSet {
            keys: vec![octet_key],
        };
        assert!(find_signing_key(&set, "hmac").is_none());
    }
}
