//! In-process synthetic OIDC provider for integration tests.
//!
//! It binds a loopback HTTP listener, serves discovery, a JWKS with an ES256 key
//! generated at test time, an auto-approving authorize endpoint with PKCE S256,
//! a token endpoint and the device authorization grant. Nothing here is used by
//! the production binary. No real provider, key or user data is involved.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use base64::Engine;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CLIENT_ID: &str = "postquay-client";
pub const KID: &str = "test-key";

fn engine() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

/// An ES256 key generated at test time.
pub struct TestKey {
    signing: SigningKey,
}

impl TestKey {
    pub fn new() -> Self {
        Self {
            signing: SigningKey::random(&mut rand::rngs::OsRng),
        }
    }

    pub fn jwk_json(&self, kid: &str) -> Value {
        let point = self.signing.verifying_key().to_encoded_point(false);
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": engine().encode(point.x().expect("x")),
            "y": engine().encode(point.y().expect("y")),
            "kid": kid,
            "alg": "ES256",
            "use": "sig",
        })
    }

    /// Sign arbitrary claims as a compact ES256 JWT with the given `kid`.
    pub fn sign(&self, kid: &str, claims: &Value) -> String {
        let header = json!({"alg": "ES256", "kid": kid, "typ": "JWT"});
        let signing_input = format!(
            "{}.{}",
            engine().encode(serde_json::to_vec(&header).expect("header")),
            engine().encode(serde_json::to_vec(claims).expect("claims"))
        );
        let signature: Signature = self.signing.sign(signing_input.as_bytes());
        format!("{signing_input}.{}", engine().encode(signature.to_bytes()))
    }
}

impl Default for TestKey {
    fn default() -> Self {
        Self::new()
    }
}

/// Re-encode a compact ES256 token with the complementary signature scalar
/// `(r, n - s)`. Both signatures verify over the same JWS signing input.
pub fn malleate_signature(token: &str) -> String {
    let (signing_input, signature) = token.rsplit_once('.').expect("compact token");
    let bytes = engine().decode(signature).expect("signature base64");
    let signature = Signature::from_slice(&bytes).expect("signature");
    let complement =
        Signature::from_scalars(signature.r(), -signature.s()).expect("complementary signature");
    format!("{signing_input}.{}", engine().encode(complement.to_bytes()))
}

#[derive(Clone)]
struct PendingCode {
    challenge: String,
    nonce: Option<String>,
    redirect_uri: String,
    client_id: String,
    subject: String,
}

#[derive(Clone)]
struct PendingDevice {
    subject: String,
}

#[derive(Clone)]
struct IssuerState {
    issuer: String,
    key: Arc<TestKey>,
    codes: Arc<Mutex<HashMap<String, PendingCode>>>,
    devices: Arc<Mutex<HashMap<String, PendingDevice>>>,
    next_subject: Arc<Mutex<Option<String>>>,
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs() as i64
}

fn challenge_for(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    engine().encode(digest)
}

fn parse_form(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn parse_query(query: Option<&str>) -> HashMap<String, String> {
    query
        .map(|query| parse_form(query.as_bytes()))
        .unwrap_or_default()
}

async fn discovery(State(state): State<IssuerState>) -> Json<Value> {
    Json(json!({
        "issuer": state.issuer,
        "authorization_endpoint": format!("{}/authorize", state.issuer),
        "token_endpoint": format!("{}/token", state.issuer),
        "jwks_uri": format!("{}/jwks", state.issuer),
        "device_authorization_endpoint": format!("{}/device", state.issuer),
    }))
}

async fn jwks(State(state): State<IssuerState>) -> Json<Value> {
    Json(json!({"keys": [state.key.jwk_json(KID)]}))
}

async fn authorize(State(state): State<IssuerState>, request: Request) -> Response {
    let params = parse_query(request.uri().query());
    let redirect_uri = match params.get("redirect_uri") {
        Some(value) if value.starts_with("http://127.0.0.1:") => value.clone(),
        _ => return (StatusCode::BAD_REQUEST, "invalid redirect_uri").into_response(),
    };
    if params.get("response_type").map(String::as_str) != Some("code")
        || params.get("client_id").map(String::as_str) != Some(CLIENT_ID)
        || params.get("code_challenge_method").map(String::as_str) != Some("S256")
        || params.get("state").is_none_or(String::is_empty)
        || params.get("nonce").is_none_or(String::is_empty)
        || params.get("code_challenge").is_none_or(String::is_empty)
    {
        return (StatusCode::BAD_REQUEST, "invalid authorize request").into_response();
    }

    let code = uuid::Uuid::new_v4().to_string();
    state.codes.lock().expect("codes").insert(
        code.clone(),
        PendingCode {
            challenge: params["code_challenge"].clone(),
            nonce: params.get("nonce").cloned(),
            redirect_uri,
            client_id: params["client_id"].clone(),
            subject: "synthetic-subject".to_owned(),
        },
    );
    let location = format!(
        "{}?code={}&state={}",
        params["redirect_uri"], code, params["state"]
    );
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header("location", location)
        .body(Body::empty())
        .expect("redirect response")
}

async fn token(State(state): State<IssuerState>, request: Request) -> Response {
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), 64 * 1024).await else {
        return (StatusCode::BAD_REQUEST, "unreadable body").into_response();
    };
    let form = parse_form(&bytes);
    let grant = form
        .get("grant_type")
        .map(String::as_str)
        .unwrap_or_default();

    let (subject, nonce) = match grant {
        "authorization_code" => {
            let Some(code) = form.get("code") else {
                return (StatusCode::BAD_REQUEST, "missing code").into_response();
            };
            let pending = match state.codes.lock().expect("codes").remove(code) {
                Some(pending) => pending,
                None => return (StatusCode::BAD_REQUEST, "unknown code").into_response(),
            };
            if form.get("client_id").map(String::as_str) != Some(pending.client_id.as_str())
                || form.get("redirect_uri").map(String::as_str)
                    != Some(pending.redirect_uri.as_str())
            {
                return (StatusCode::BAD_REQUEST, "client mismatch").into_response();
            }
            let verifier = match form.get("code_verifier") {
                Some(verifier) => verifier,
                None => return (StatusCode::BAD_REQUEST, "missing verifier").into_response(),
            };
            if challenge_for(verifier) != pending.challenge {
                return (StatusCode::BAD_REQUEST, "pkce mismatch").into_response();
            }
            (pending.subject, pending.nonce)
        }
        "urn:ietf:params:oauth:grant-type:device_code" => {
            let Some(device_code) = form.get("device_code") else {
                return (StatusCode::BAD_REQUEST, "missing device code").into_response();
            };
            let pending = match state.devices.lock().expect("devices").get(device_code) {
                Some(pending) => pending.clone(),
                None => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": "expired_token"})),
                    )
                        .into_response();
                }
            };
            (pending.subject, None)
        }
        _ => return (StatusCode::BAD_REQUEST, "unsupported grant").into_response(),
    };

    let now = now_seconds();
    let mut claims = json!({
        "iss": state.issuer,
        "aud": CLIENT_ID,
        "sub": subject,
        "iat": now,
        "nbf": now,
        "exp": now + 900,
        "jti": uuid::Uuid::new_v4().to_string(),
        "preferred_username": "synthetic-user",
    });
    if let Some(nonce) = nonce {
        claims["nonce"] = json!(nonce);
    }
    let id_token = state.key.sign(KID, &claims);
    Json(json!({
        "id_token": id_token,
        "access_token": "issuer-access-token",
        "token_type": "Bearer",
        "expires_in": 900,
    }))
    .into_response()
}

async fn device(State(state): State<IssuerState>) -> Json<Value> {
    let device_code = uuid::Uuid::new_v4().to_string();
    let user_code = "TEST-CODE".to_owned();
    let subject = state
        .next_subject
        .lock()
        .expect("next subject")
        .take()
        .unwrap_or_else(|| "synthetic-subject".to_owned());
    state
        .devices
        .lock()
        .expect("devices")
        .insert(device_code.clone(), PendingDevice { subject });
    Json(json!({
        "device_code": device_code,
        "user_code": user_code,
        "verification_uri": format!("{}/device", state.issuer),
        "verification_uri_complete": format!("{}/device?user_code={user_code}", state.issuer),
        "expires_in": 300,
        "interval": 1,
    }))
}

fn router(state: IssuerState) -> Router {
    Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(jwks))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .route("/device", post(device))
        .with_state(state)
}

/// A running synthetic provider. The runtime is kept alive for the lifetime of
/// the value; dropping it stops the server.
pub struct TestIssuer {
    issuer: String,
    key: Arc<TestKey>,
    next_subject: Arc<Mutex<Option<String>>>,
    _runtime: tokio::runtime::Runtime,
}

impl TestIssuer {
    pub fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test issuer");
        listener
            .set_nonblocking(true)
            .expect("nonblocking test issuer");
        let address = listener.local_addr().expect("issuer address");
        let issuer = format!("http://{address}");
        let key = Arc::new(TestKey::new());
        let next_subject = Arc::new(Mutex::new(None));
        let state = IssuerState {
            issuer: issuer.clone(),
            key: Arc::clone(&key),
            codes: Arc::new(Mutex::new(HashMap::new())),
            devices: Arc::new(Mutex::new(HashMap::new())),
            next_subject: Arc::clone(&next_subject),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("test issuer runtime");
        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            let _ = axum::serve(listener, router(state)).await;
        });
        Self {
            issuer,
            key,
            next_subject,
            _runtime: runtime,
        }
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// The subject the next device-flow request enrolls. Tests use this to give
    /// each synthetic daemon its own account; it never touches a real provider.
    pub fn set_next_subject(&self, subject: &str) {
        *self.next_subject.lock().expect("next subject") = Some(subject.to_owned());
    }

    pub fn client_id(&self) -> &'static str {
        CLIENT_ID
    }

    pub fn key(&self) -> &TestKey {
        &self.key
    }

    /// A standard browser-flow ID token for `sub` with the given nonce.
    pub fn browser_token(&self, sub: &str, nonce: &str) -> String {
        let now = now_seconds();
        self.key.sign(
            KID,
            &json!({
                "iss": self.issuer,
                "aud": CLIENT_ID,
                "sub": sub,
                "iat": now,
                "nbf": now,
                "exp": now + 900,
                "jti": uuid::Uuid::new_v4().to_string(),
                "nonce": nonce,
                "preferred_username": "synthetic-user",
            }),
        )
    }

    /// A standard device-flow ID token for `sub` (no nonce).
    pub fn device_token(&self, sub: &str) -> String {
        let now = now_seconds();
        self.key.sign(
            KID,
            &json!({
                "iss": self.issuer,
                "aud": CLIENT_ID,
                "sub": sub,
                "iat": now,
                "nbf": now,
                "exp": now + 900,
                "jti": uuid::Uuid::new_v4().to_string(),
                "preferred_username": "synthetic-user",
            }),
        )
    }
}
