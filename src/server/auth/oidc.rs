//! Identity-token validation for the server.
//!
//! ES256 only. The compact token is capped at 16 KiB. Signature keys come from
//! the bounded JWKS cache. Issuer and audience are checked by the decoder;
//! expiry, not-before and issued-at are checked against the injected clock so
//! tests never depend on an environment seam. The browser flow requires a
//! nonce echo; the device flow may omit it only when device code is enabled and
//! `iat` is within five minutes. Replay is keyed on the JWS signing input
//! (`base64url(header) "." base64url(payload)`), not the compact token, so an
//! ECDSA signature re-encoded as `(r, n - s)` cannot bypass it. The refusal
//! happens in the exchange transaction, not here.

use crate::server::auth::config::AuthConfig;
use crate::server::auth::jwks::JwksCache;
use crate::server::error::AuthError;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_ID_TOKEN_BYTES: usize = 16 * 1024;
pub const DEVICE_FLOW_MAX_AGE_SECONDS: i64 = 300;
/// An identity token may not claim a lifetime far beyond a normal sign-in.
/// This also keeps expiry arithmetic bounded before it reaches the database.
pub const MAX_ID_TOKEN_LIFETIME_SECONDS: i64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Browser,
    Device,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedIdToken {
    pub subject: String,
    pub issuer: String,
    pub username: Option<String>,
    pub expires_at_epoch: i64,
    pub token_hash: [u8; 32],
}

#[derive(Debug, Deserialize)]
struct Audience(
    #[allow(dead_code)]
    #[serde(with = "audience")]
    Vec<String>,
);

mod audience {
    use serde::Deserializer;
    use serde::de::{self, Visitor};
    use std::fmt;

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AudienceVisitor;

        impl<'de> Visitor<'de> for AudienceVisitor {
            type Value = Vec<String>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string or an array of strings")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(vec![value.to_owned()])
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(vec![value])
            }

            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element::<String>()? {
                    values.push(value);
                }
                Ok(values)
            }
        }

        deserializer.deserialize_any(AudienceVisitor)
    }
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    iss: String,
    #[allow(dead_code)] // Validated by the decoder against the configured client.
    aud: Audience,
    exp: i64,
    #[serde(default)]
    nbf: Option<i64>,
    iat: i64,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

pub fn validate_id_token(
    cache: &JwksCache,
    config: &AuthConfig,
    token: &str,
    flow: Flow,
    nonce: Option<&str>,
    now: SystemTime,
) -> Result<ValidatedIdToken, AuthError> {
    if token.len() > MAX_ID_TOKEN_BYTES {
        return Err(AuthError::PayloadTooLarge);
    }
    if flow == Flow::Device && !config.device_code {
        return Err(AuthError::InvalidRequest);
    }

    let header = decode_header(token).map_err(|_| AuthError::InvalidToken)?;
    if header.alg != Algorithm::ES256 {
        return Err(AuthError::InvalidToken);
    }
    let kid = header.kid.as_deref().ok_or(AuthError::InvalidToken)?;

    let jwk = cache.key_for(&config.issuer, kid)?;
    let key = DecodingKey::from_jwk(&jwk).map_err(|_| AuthError::InvalidToken)?;

    let mut validation = Validation::new(Algorithm::ES256);
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.leeway = config.clock_skew.as_secs();
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    validation.set_audience(&[config.client_id.as_str()]);
    validation.set_issuer(&[config.issuer.as_str()]);

    let data = decode::<Claims>(token, &key, &validation).map_err(|_| AuthError::InvalidToken)?;
    let claims = data.claims;
    let signing_input = signing_input(token).ok_or(AuthError::InvalidToken)?;

    if claims.sub.trim().is_empty() {
        return Err(AuthError::InvalidToken);
    }
    if claims.iss != config.issuer {
        return Err(AuthError::InvalidToken);
    }

    let now_seconds = unix_seconds(now);
    let skew = config.clock_skew.as_secs() as i64;

    if now_seconds > claims.exp.saturating_add(skew) {
        return Err(AuthError::TokenExpired);
    }
    if claims.exp > now_seconds.saturating_add(MAX_ID_TOKEN_LIFETIME_SECONDS) {
        return Err(AuthError::InvalidToken);
    }
    if let Some(not_before) = claims.nbf
        && now_seconds.saturating_add(skew) < not_before
    {
        return Err(AuthError::InvalidToken);
    }
    if claims.iat > now_seconds.saturating_add(skew) {
        return Err(AuthError::InvalidToken);
    }

    match flow {
        Flow::Browser => {
            if claims.iat < now_seconds.saturating_sub(skew) {
                return Err(AuthError::InvalidToken);
            }
            let expected = nonce
                .filter(|value| !value.is_empty())
                .ok_or(AuthError::NonceMismatch)?;
            if claims.nonce.as_deref() != Some(expected) {
                return Err(AuthError::NonceMismatch);
            }
        }
        Flow::Device => {
            if claims.iat < now_seconds.saturating_sub(DEVICE_FLOW_MAX_AGE_SECONDS) {
                return Err(AuthError::InvalidToken);
            }
        }
    }

    let username = claims
        .preferred_username
        .or(claims.email)
        .or(claims.name)
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
        });

    Ok(ValidatedIdToken {
        subject: claims.sub,
        issuer: claims.iss,
        username,
        expires_at_epoch: claims.exp,
        token_hash: hash_bytes(signing_input.as_bytes()),
    })
}

/// The JWS signing input is the bytes before the second `.`: the encoded header
/// and payload. The signature encoding is deliberately excluded because ES256
/// accepts both `(r, s)` and `(r, n - s)` for the same content.
fn signing_input(token: &str) -> Option<&str> {
    let (input, signature) = token.rsplit_once('.')?;
    if signature.is_empty() || input.matches('.').count() != 1 {
        return None;
    }
    Some(input)
}

pub fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

pub fn unix_seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(error) => -(error.duration().as_secs() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::auth::jwks::{FetchError, JwksCache, OidcFetcher};
    use crate::server::auth::tokens::{self, ExchangeInput};
    use crate::server::test_support::{FixedClock, migrated_connection};
    use base64::Engine;
    use jsonwebtoken::jwk::{
        AlgorithmParameters, CommonParameters, EllipticCurve, EllipticCurveKeyParameters,
        EllipticCurveKeyType, Jwk, JwkSet, KeyAlgorithm,
    };
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use std::sync::{Arc, Mutex};

    const ISSUER: &str = "https://id.example.test";
    const CLIENT_ID: &str = "postquay-client";
    const KID: &str = "test-key";

    fn engine() -> base64::engine::GeneralPurpose {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
    }

    struct TestKey {
        signing: SigningKey,
    }

    impl TestKey {
        fn new() -> Self {
            Self {
                signing: SigningKey::random(&mut rand::rngs::OsRng),
            }
        }

        fn jwk(&self) -> Jwk {
            let point = self.signing.verifying_key().to_encoded_point(false);
            Jwk {
                common: CommonParameters {
                    key_id: Some(KID.to_owned()),
                    key_algorithm: Some(KeyAlgorithm::ES256),
                    ..CommonParameters::default()
                },
                algorithm: AlgorithmParameters::EllipticCurve(EllipticCurveKeyParameters {
                    key_type: EllipticCurveKeyType::EC,
                    curve: EllipticCurve::P256,
                    x: engine().encode(point.x().expect("x")),
                    y: engine().encode(point.y().expect("y")),
                }),
            }
        }

        fn sign(&self, claims: &serde_json::Value) -> String {
            let header = serde_json::json!({"alg": "ES256", "kid": KID, "typ": "JWT"});
            let signing_input = format!(
                "{}.{}",
                engine().encode(serde_json::to_vec(&header).unwrap()),
                engine().encode(serde_json::to_vec(claims).unwrap())
            );
            let signature: Signature = self.signing.sign(signing_input.as_bytes());
            format!("{signing_input}.{}", engine().encode(signature.to_bytes()))
        }
    }

    #[derive(Default)]
    struct FakeFetcher {
        documents: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    }

    impl FakeFetcher {
        fn with_key(key: &TestKey) -> Self {
            let keys = JwkSet {
                keys: vec![key.jwk()],
            };
            let mut documents = std::collections::HashMap::new();
            documents.insert(
                format!("{ISSUER}/.well-known/openid-configuration"),
                serde_json::to_vec(&serde_json::json!({
                    "issuer": ISSUER,
                    "jwks_uri": format!("{ISSUER}/jwks"),
                }))
                .unwrap(),
            );
            documents.insert(format!("{ISSUER}/jwks"), serde_json::to_vec(&keys).unwrap());
            Self {
                documents: Mutex::new(documents),
            }
        }
    }

    impl OidcFetcher for FakeFetcher {
        fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError> {
            self.documents
                .lock()
                .expect("documents")
                .get(url)
                .cloned()
                .ok_or(FetchError::Status)
        }
    }

    fn config() -> AuthConfig {
        AuthConfig::validate(
            ISSUER,
            CLIENT_ID,
            &["openid".to_owned()],
            true,
            900,
            2_592_000,
            300,
            60,
            false,
        )
        .expect("config")
    }

    fn cache(key: &TestKey, clock: Arc<FixedClock>) -> JwksCache {
        JwksCache::new(
            Arc::new(FakeFetcher::with_key(key)),
            clock,
            std::time::Duration::from_secs(300),
        )
    }

    fn claims(now: i64) -> serde_json::Value {
        serde_json::json!({
            "sub": "subject-1",
            "iss": ISSUER,
            "aud": CLIENT_ID,
            "exp": now + 600,
            "iat": now,
            "nonce": "nonce-1",
            "preferred_username": "synthetic-user",
        })
    }

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds)
    }

    /// Re-encode an ES256 token with the complementary signature scalar
    /// `(r, n - s)`. Both forms verify over the same signing input.
    fn malleate(token: &str) -> String {
        let (signing_input, signature) = token.rsplit_once('.').expect("compact token");
        let bytes = engine().decode(signature).expect("signature base64");
        let signature = Signature::from_slice(&bytes).expect("signature");
        let complement = Signature::from_scalars(signature.r(), -signature.s())
            .expect("complementary signature");
        format!("{signing_input}.{}", engine().encode(complement.to_bytes()))
    }

    #[test]
    fn refuses_a_replay_after_es256_signature_malleability() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));
        let token = key.sign(&claims(now as i64));
        let reencoded = malleate(&token);
        assert_ne!(token, reencoded, "the signature encoding must change");

        let original = validate_id_token(
            &cache(&key, clock.clone()),
            &config(),
            &token,
            Flow::Browser,
            Some("nonce-1"),
            at(now),
        )
        .expect("original token");
        let malleated = validate_id_token(
            &cache(&key, clock),
            &config(),
            &reencoded,
            Flow::Browser,
            Some("nonce-1"),
            at(now),
        )
        .expect("the complementary signature also verifies");
        assert_eq!(
            original.token_hash, malleated.token_hash,
            "the replay key is the JWS signing input, not the encoded signature"
        );

        let mut connection = migrated_connection();
        let org_id = uuid::Uuid::new_v4().to_string();
        let account_id = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, 'Synthetic A', '2026-01-01T00:00:00Z')",
                rusqlite::params![org_id],
            )
            .expect("organisation");
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, ?2, 'subject-1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![account_id, ISSUER],
            )
            .expect("account");
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![org_id, account_id],
            )
            .expect("membership");
        let input = |hash| ExchangeInput {
            issuer: ISSUER.to_owned(),
            subject: "subject-1".to_owned(),
            username: Some("synthetic-user".to_owned()),
            id_token_hash: hash,
            id_token_expires_at: original.expires_at_epoch,
            requested_device_id: None,
            hostname_label: "synthetic-host".to_owned(),
            platform: Some("linux".to_owned()),
            organisation_id: None,
            now: at(now),
            access_ttl: std::time::Duration::from_secs(900),
            refresh_ttl: std::time::Duration::from_secs(2_592_000),
        };
        tokens::exchange(&mut connection, &input(original.token_hash)).expect("first exchange");
        assert_eq!(
            tokens::exchange(&mut connection, &input(malleated.token_hash)).unwrap_err(),
            AuthError::IdTokenReplayed
        );
        for table in [
            "accounts",
            "devices",
            "refresh_credentials",
            "access_tokens",
            "exchanged_id_tokens",
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count rows");
            assert_eq!(count, 1, "the replay wrote no new {table} row");
        }
    }

    #[test]
    fn refuses_an_oversized_id_token_before_decoding() {
        let clock = Arc::new(FixedClock::at(1_000));
        let token = "x".repeat(MAX_ID_TOKEN_BYTES + 1);
        let error = validate_id_token(
            &cache(&TestKey::new(), clock),
            &config(),
            &token,
            Flow::Browser,
            Some("nonce"),
            at(1_000),
        )
        .expect_err("oversized");
        assert_eq!(error, AuthError::PayloadTooLarge);
    }

    #[test]
    fn refuses_a_non_es256_algorithm_and_a_missing_kid() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));
        let claims = claims(now as i64);

        let header = serde_json::json!({"alg": "HS256", "kid": KID});
        let token = format!(
            "{}.{}.{}",
            engine().encode(serde_json::to_vec(&header).unwrap()),
            engine().encode(serde_json::to_vec(&claims).unwrap()),
            engine().encode([0u8; 64])
        );
        let error = validate_id_token(
            &cache(&key, clock.clone()),
            &config(),
            &token,
            Flow::Browser,
            Some("nonce-1"),
            at(now),
        )
        .expect_err("hs256");
        assert_eq!(error, AuthError::InvalidToken);

        let header = serde_json::json!({"alg": "ES256"});
        let token = format!(
            "{}.{}.{}",
            engine().encode(serde_json::to_vec(&header).unwrap()),
            engine().encode(serde_json::to_vec(&claims).unwrap()),
            engine().encode([0u8; 64])
        );
        let error = validate_id_token(
            &cache(&key, clock),
            &config(),
            &token,
            Flow::Browser,
            Some("nonce-1"),
            at(now),
        )
        .expect_err("missing kid");
        assert_eq!(error, AuthError::InvalidToken);
    }

    #[test]
    fn the_browser_flow_requires_a_matching_nonce() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));
        let token = key.sign(&claims(now as i64));

        assert_eq!(
            validate_id_token(
                &cache(&key, clock.clone()),
                &config(),
                &token,
                Flow::Browser,
                None,
                at(now)
            )
            .unwrap_err(),
            AuthError::NonceMismatch
        );
        assert_eq!(
            validate_id_token(
                &cache(&key, clock.clone()),
                &config(),
                &token,
                Flow::Browser,
                Some("other-nonce"),
                at(now)
            )
            .unwrap_err(),
            AuthError::NonceMismatch
        );
        let validated = validate_id_token(
            &cache(&key, clock),
            &config(),
            &token,
            Flow::Browser,
            Some("nonce-1"),
            at(now),
        )
        .expect("valid");
        assert_eq!(validated.subject, "subject-1");
        assert_eq!(validated.username.as_deref(), Some("synthetic-user"));
    }

    #[test]
    fn rejects_a_wrong_issuer_audience_or_signature() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));

        let mut wrong_issuer = claims(now as i64);
        wrong_issuer["iss"] = serde_json::json!("https://other.example.test");
        let token = key.sign(&wrong_issuer);
        assert_eq!(
            validate_id_token(
                &cache(&key, clock.clone()),
                &config(),
                &token,
                Flow::Browser,
                Some("nonce-1"),
                at(now)
            )
            .unwrap_err(),
            AuthError::InvalidToken
        );

        let mut wrong_audience = claims(now as i64);
        wrong_audience["aud"] = serde_json::json!("other-client");
        let token = key.sign(&wrong_audience);
        assert_eq!(
            validate_id_token(
                &cache(&key, clock.clone()),
                &config(),
                &token,
                Flow::Browser,
                Some("nonce-1"),
                at(now)
            )
            .unwrap_err(),
            AuthError::InvalidToken
        );

        let mut audience_array = claims(now as i64);
        audience_array["aud"] = serde_json::json!(["other-client", CLIENT_ID]);
        let token = key.sign(&audience_array);
        validate_id_token(
            &cache(&key, clock.clone()),
            &config(),
            &token,
            Flow::Browser,
            Some("nonce-1"),
            at(now),
        )
        .expect("an audience array containing the client is accepted");

        let token = key.sign(&claims(now as i64));
        let mut tampered = token.into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(tampered).unwrap();
        assert_eq!(
            validate_id_token(
                &cache(&key, clock),
                &config(),
                &tampered,
                Flow::Browser,
                Some("nonce-1"),
                at(now)
            )
            .unwrap_err(),
            AuthError::InvalidToken
        );
    }

    #[test]
    fn rejects_expired_future_and_stale_issued_at_values() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));

        let mut expired = claims(now as i64);
        expired["exp"] = serde_json::json!((now as i64) - 120);
        let token = key.sign(&expired);
        assert_eq!(
            validate_id_token(
                &cache(&key, clock.clone()),
                &config(),
                &token,
                Flow::Browser,
                Some("nonce-1"),
                at(now)
            )
            .unwrap_err(),
            AuthError::TokenExpired
        );

        let mut future = claims(now as i64);
        future["nbf"] = serde_json::json!((now as i64) + 120);
        let token = key.sign(&future);
        assert_eq!(
            validate_id_token(
                &cache(&key, clock.clone()),
                &config(),
                &token,
                Flow::Browser,
                Some("nonce-1"),
                at(now)
            )
            .unwrap_err(),
            AuthError::InvalidToken
        );

        let mut stale = claims(now as i64);
        stale["iat"] = serde_json::json!((now as i64) - 120);
        let token = key.sign(&stale);
        assert_eq!(
            validate_id_token(
                &cache(&key, clock),
                &config(),
                &token,
                Flow::Browser,
                Some("nonce-1"),
                at(now)
            )
            .unwrap_err(),
            AuthError::InvalidToken
        );
    }

    #[test]
    fn refuses_an_absurd_future_expiry() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));
        let mut claims = claims(now as i64);
        claims["exp"] = serde_json::json!((now as i64) + MAX_ID_TOKEN_LIFETIME_SECONDS + 1);
        let token = key.sign(&claims);
        assert_eq!(
            validate_id_token(
                &cache(&key, clock),
                &config(),
                &token,
                Flow::Browser,
                Some("nonce-1"),
                at(now)
            )
            .unwrap_err(),
            AuthError::InvalidToken
        );
    }

    #[test]
    fn accepts_a_token_within_the_clock_skew() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));
        let mut skewed = claims(now as i64);
        skewed["exp"] = serde_json::json!((now as i64) - 30);
        skewed["iat"] = serde_json::json!((now as i64) + 30);
        let token = key.sign(&skewed);
        validate_id_token(
            &cache(&key, clock),
            &config(),
            &token,
            Flow::Browser,
            Some("nonce-1"),
            at(now),
        )
        .expect("within skew");
    }

    #[test]
    fn the_device_flow_may_omit_the_nonce_only_when_device_code_is_enabled() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));
        let mut claims = claims(now as i64);
        claims.as_object_mut().unwrap().remove("nonce");
        let token = key.sign(&claims);

        let error = validate_id_token(
            &cache(&key, clock.clone()),
            &config(),
            &token,
            Flow::Browser,
            Some("nonce"),
            at(now),
        )
        .expect_err("browser needs a nonce");
        assert_eq!(error, AuthError::NonceMismatch);

        let mut disabled = config();
        disabled.device_code = false;
        assert_eq!(
            validate_id_token(
                &cache(&key, clock.clone()),
                &disabled,
                &token,
                Flow::Device,
                None,
                at(now)
            )
            .unwrap_err(),
            AuthError::InvalidRequest
        );

        validate_id_token(
            &cache(&key, clock),
            &config(),
            &token,
            Flow::Device,
            None,
            at(now),
        )
        .expect("device flow without a nonce");
    }

    #[test]
    fn the_device_flow_rejects_an_iat_older_than_five_minutes() {
        let now = 1_000u64;
        let key = TestKey::new();
        let clock = Arc::new(FixedClock::at(now));
        let mut claims = claims((now - 400) as i64);
        claims["exp"] = serde_json::json!(now + 600);
        claims.as_object_mut().unwrap().remove("nonce");
        let token = key.sign(&claims);
        let error = validate_id_token(
            &cache(&key, clock),
            &config(),
            &token,
            Flow::Device,
            None,
            at(now),
        )
        .expect_err("stale iat");
        assert_eq!(error, AuthError::InvalidToken);
    }
}
