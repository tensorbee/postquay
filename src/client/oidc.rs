//! Browser authorization-code + PKCE S256 and the device authorization grant.
//!
//! The browser flow uses a random `state`, `nonce` and verifier, the exact
//! loopback callback `http://127.0.0.1:<port>/callback`, and opens the URL
//! through `BROWSER` when set (tests use a no-op command). The device flow
//! handles `authorization_pending`, `slow_down`, `expired_token` and
//! `access_denied`. No code, verifier, state or nonce is ever printed.

use super::ClientError;
use super::http::{self, ServerAuthConfig};
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::time::{Duration, Instant};
use url::Url;
use zeroize::Zeroizing;

pub const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEVICE_FLOW_MAX_WAIT: Duration = Duration::from_secs(1_800);
pub const MAX_CALLBACK_REQUEST: usize = 8 * 1024;
pub const RANDOM_BYTES: usize = 32;

#[derive(Debug, Clone, Deserialize)]
pub struct Discovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub device_authorization_endpoint: Option<String>,
}

/// Fetch and validate the provider discovery document. The discovered issuer
/// must equal the configured issuer exactly.
pub fn discover(issuer: &str) -> Result<Discovery, ClientError> {
    let response = http::get(&format!("{issuer}/.well-known/openid-configuration"))?;
    if response.status != 200 {
        return Err(ClientError::OidcDiscoveryFailed);
    }
    let discovery: Discovery =
        serde_json::from_value(response.body).map_err(|_| ClientError::OidcDiscoveryFailed)?;
    if discovery.issuer != issuer
        || discovery.authorization_endpoint.is_empty()
        || discovery.token_endpoint.is_empty()
        || !endpoint_is_secure(&discovery.authorization_endpoint)
        || !endpoint_is_secure(&discovery.token_endpoint)
        || discovery
            .device_authorization_endpoint
            .as_deref()
            .is_some_and(|endpoint| !endpoint_is_secure(endpoint))
    {
        return Err(ClientError::OidcDiscoveryFailed);
    }
    Ok(discovery)
}

/// OIDC endpoints must use https, or loopback http for development, and must
/// not carry credentials or a fragment.
fn endpoint_is_secure(endpoint: &str) -> bool {
    let Ok(url) = Url::parse(endpoint) else {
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
        "http" => super::host_is_loopback(url.host_str()),
        _ => false,
    }
}

fn random_string() -> Zeroizing<String> {
    let mut bytes = [0u8; RANDOM_BYTES];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    Zeroizing::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

pub struct Pkce {
    pub verifier: Zeroizing<String>,
    pub challenge: String,
}

impl std::fmt::Debug for Pkce {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Pkce")
            .field("verifier", &"<redacted>")
            .field("challenge", &self.challenge)
            .finish()
    }
}

pub fn generate_pkce() -> Pkce {
    let verifier = random_string();
    let challenge = challenge_for(&verifier);
    Pkce {
        verifier,
        challenge,
    }
}

/// S256 challenge: base64url(SHA-256(ASCII verifier)).
pub fn challenge_for(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

pub fn random_state() -> Zeroizing<String> {
    random_string()
}

pub fn random_nonce() -> Zeroizing<String> {
    random_string()
}

/// One in-flight browser sign-in. The listener stays bound until the callback
/// arrives, so the exact redirect URI is known before the URL is built.
pub struct BrowserFlow {
    pub authorize_url: String,
    pub redirect_uri: String,
    pub state: Zeroizing<String>,
    pub nonce: Zeroizing<String>,
    verifier: Zeroizing<String>,
    listener: TcpListener,
}

impl BrowserFlow {
    pub fn start(discovery: &Discovery, config: &ServerAuthConfig) -> Result<Self, ClientError> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| ClientError::OidcTimeout)?;
        listener
            .set_nonblocking(true)
            .map_err(|_| ClientError::OidcTimeout)?;
        let port = listener
            .local_addr()
            .map_err(|_| ClientError::OidcTimeout)?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let state = random_state();
        let nonce = random_nonce();
        let pkce = generate_pkce();

        let mut url = Url::parse(&discovery.authorization_endpoint)
            .map_err(|_| ClientError::OidcDiscoveryFailed)?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &config.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("scope", &config.scopes.join(" "))
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256");

        Ok(Self {
            authorize_url: url.to_string(),
            redirect_uri,
            state,
            nonce,
            verifier: pkce.verifier,
            listener,
        })
    }

    /// Open the authorize URL through the system browser or `BROWSER`.
    pub fn open(&self) -> Result<(), ClientError> {
        open_browser(&self.authorize_url)
    }

    /// Wait for the loopback callback and return the authorization code.
    pub fn wait_for_code(&self) -> Result<Zeroizing<String>, ClientError> {
        self.wait_for_code_until(Instant::now() + CALLBACK_TIMEOUT)
    }

    fn wait_for_code_until(&self, deadline: Instant) -> Result<Zeroizing<String>, ClientError> {
        loop {
            if Instant::now() >= deadline {
                return Err(ClientError::OidcTimeout);
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(result) = handle_callback(stream, &self.state)? {
                        return result;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return Err(ClientError::OidcTimeout),
            }
        }
    }

    /// Exchange the authorization code at the token endpoint and return the
    /// compact ID token.
    pub fn finish(
        &self,
        discovery: &Discovery,
        config: &ServerAuthConfig,
        code: &str,
    ) -> Result<Zeroizing<String>, ClientError> {
        let response = http::post_form(
            &discovery.token_endpoint,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &self.redirect_uri),
                ("client_id", &config.client_id),
                ("code_verifier", &self.verifier),
            ],
        )?;
        if response.status != 200 {
            return Err(ClientError::OidcDiscoveryFailed);
        }
        let id_token = response
            .body
            .get("id_token")
            .and_then(Value::as_str)
            .ok_or(ClientError::OidcDiscoveryFailed)?;
        Ok(Zeroizing::new(id_token.to_owned()))
    }
}

fn handle_callback(
    mut stream: TcpStream,
    expected_state: &str,
) -> Result<Option<Result<Zeroizing<String>, ClientError>>, ClientError> {
    // On macOS an accepted socket inherits the listener's non-blocking mode, so
    // the read below would fail before the browser's request arrives.
    stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_read_timeout(Some(Duration::from_secs(5))))
        .map_err(|_| ClientError::OidcTimeout)?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.len() > MAX_CALLBACK_REQUEST {
                    let _ = respond(&mut stream, 400, "Request too large.");
                    return Ok(Some(Err(ClientError::OidcStateMismatch)));
                }
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return Ok(None),
        }
    }

    let text = String::from_utf8_lossy(&buffer);
    let Some(line) = text.lines().next() else {
        return Ok(None);
    };
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        let _ = respond(&mut stream, 405, "Method not allowed.");
        return Ok(None);
    }
    let Some((path, query)) = target.split_once('?') else {
        let _ = respond(&mut stream, 404, "Not found.");
        return Ok(None);
    };
    if path != "/callback" {
        let _ = respond(&mut stream, 404, "Not found.");
        return Ok(None);
    }

    let params: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();

    if let Some(error) = params.get("error") {
        let _ = respond(&mut stream, 400, "Sign-in was not completed.");
        return Ok(Some(Err(if error == "access_denied" {
            ClientError::OidcDeviceFlowDenied
        } else {
            ClientError::OidcDiscoveryFailed
        })));
    }
    if params.get("state").map(String::as_str) != Some(expected_state) {
        let _ = respond(&mut stream, 400, "State mismatch.");
        return Ok(Some(Err(ClientError::OidcStateMismatch)));
    }
    let Some(code) = params.get("code").filter(|value| !value.is_empty()) else {
        let _ = respond(&mut stream, 400, "Missing code.");
        return Ok(Some(Err(ClientError::OidcStateMismatch)));
    };
    let _ = respond(
        &mut stream,
        200,
        "Sign-in complete. You can close this window.",
    );
    Ok(Some(Ok(Zeroizing::new(code.clone()))))
}

fn respond(stream: &mut TcpStream, status: u16, message: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let body = format!("<html><body>{message}</body></html>");
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

/// Open the authorize URL through `BROWSER` when set, otherwise the platform
/// opener. The URL is never printed because it carries state and nonce.
pub fn open_browser(url: &str) -> Result<(), ClientError> {
    if let Some(browser) = std::env::var_os("BROWSER") {
        Command::new(browser)
            .arg(url)
            .spawn()
            .map_err(|_| ClientError::OidcDiscoveryFailed)?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|_| ClientError::OidcDiscoveryFailed)?;
    }
    #[cfg(windows)]
    {
        // Avoid `cmd /C start`: the authorize URL contains `&` query
        // separators, and cmd could interpret them as extra commands.
        Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map_err(|_| ClientError::OidcDiscoveryFailed)?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|_| ClientError::OidcDiscoveryFailed)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = url;
        return Err(ClientError::UnsupportedPlatform);
    }
    Ok(())
}

/// A device authorization grant returned by the provider.
pub struct DeviceGrant {
    pub device_code: Zeroizing<String>,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

impl std::fmt::Debug for DeviceGrant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeviceGrant")
            .field("device_code", &"<redacted>")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish()
    }
}

#[derive(Deserialize)]
struct DeviceAuthorizationResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    expires_in: u64,
    #[serde(default = "default_interval")]
    interval: u64,
}

fn default_interval() -> u64 {
    5
}

/// The provider's device grant must carry bounded, control-free values and
/// point the user at a secure verification page. The user code is displayed,
/// so terminal controls are refused rather than escaped.
fn validate_device_grant(grant: &DeviceAuthorizationResponse) -> Result<(), ClientError> {
    if grant.device_code.is_empty()
        || grant.device_code.len() > 512
        || grant.user_code.is_empty()
        || grant.user_code.len() > 64
        || grant.user_code.chars().any(char::is_control)
        || !endpoint_is_secure(&grant.verification_uri)
        || grant
            .verification_uri_complete
            .as_deref()
            .is_some_and(|uri| !endpoint_is_secure(uri))
    {
        return Err(ClientError::OidcDiscoveryFailed);
    }
    Ok(())
}

pub fn start_device(
    discovery: &Discovery,
    config: &ServerAuthConfig,
) -> Result<DeviceGrant, ClientError> {
    let endpoint = discovery
        .device_authorization_endpoint
        .as_deref()
        .ok_or(ClientError::UnsupportedDeviceCode)?;
    let response = http::post_form(
        endpoint,
        &[
            ("client_id", &config.client_id),
            ("scope", &config.scopes.join(" ")),
        ],
    )?;
    if response.status != 200 {
        return Err(ClientError::UnsupportedDeviceCode);
    }
    let grant: DeviceAuthorizationResponse =
        serde_json::from_value(response.body).map_err(|_| ClientError::OidcDiscoveryFailed)?;
    validate_device_grant(&grant)?;
    Ok(DeviceGrant {
        device_code: Zeroizing::new(grant.device_code),
        user_code: grant.user_code,
        verification_uri: grant.verification_uri,
        verification_uri_complete: grant.verification_uri_complete,
        expires_in: grant.expires_in,
        interval: grant.interval.max(1),
    })
}

/// The state encoded by one device-token poll response.
enum PollAction {
    Token(Zeroizing<String>),
    Pending,
    SlowDown,
    Expired,
    Denied,
    Failed,
}

fn poll_action(response: &http::HttpResponse) -> PollAction {
    if response.status == 200 {
        return match response.body.get("id_token").and_then(Value::as_str) {
            Some(token) => PollAction::Token(Zeroizing::new(token.to_owned())),
            None => PollAction::Failed,
        };
    }
    match response
        .body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "authorization_pending" => PollAction::Pending,
        "slow_down" => PollAction::SlowDown,
        "expired_token" => PollAction::Expired,
        "access_denied" => PollAction::Denied,
        _ => PollAction::Failed,
    }
}

/// Poll the token endpoint until the grant is approved or fails. `notify` is
/// called once with the user-facing verification instructions; the device code
/// itself is never shown.
pub fn poll_device(
    discovery: &Discovery,
    config: &ServerAuthConfig,
    grant: &DeviceGrant,
    notify: impl FnOnce(&DeviceGrant),
) -> Result<Zeroizing<String>, ClientError> {
    notify(grant);
    let wait = Duration::from_secs(grant.expires_in.min(DEVICE_FLOW_MAX_WAIT.as_secs()));
    let deadline = Instant::now() + wait;
    // A server-supplied polling interval is bounded so a buggy or hostile
    // provider cannot stall the CLI past the grant lifetime.
    let mut interval = grant.interval.clamp(1, 60);

    loop {
        if Instant::now() >= deadline {
            return Err(ClientError::OidcDeviceFlowExpired);
        }
        let response = http::post_form(
            &discovery.token_endpoint,
            &[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", &grant.device_code),
                ("client_id", &config.client_id),
            ],
        )?;
        match poll_action(&response) {
            PollAction::Token(token) => return Ok(token),
            PollAction::Pending => std::thread::sleep(Duration::from_secs(interval)),
            PollAction::SlowDown => {
                interval = interval.saturating_add(5).min(60);
                std::thread::sleep(Duration::from_secs(interval));
            }
            PollAction::Expired => return Err(ClientError::OidcDeviceFlowExpired),
            PollAction::Denied => return Err(ClientError::OidcDeviceFlowDenied),
            PollAction::Failed => return Err(ClientError::OidcDiscoveryFailed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_redacts_the_pkce_verifier_and_device_code() {
        let pkce = generate_pkce();
        let debug = format!("{pkce:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains(pkce.verifier.as_str()));

        let grant = DeviceGrant {
            device_code: Zeroizing::new("DEVICE-SECRET-CODE".to_owned()),
            user_code: "TEST-CODE".to_owned(),
            verification_uri: "http://127.0.0.1/device".to_owned(),
            verification_uri_complete: None,
            expires_in: 300,
            interval: 5,
        };
        let debug = format!("{grant:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("DEVICE-SECRET-CODE"));
    }

    #[test]
    fn discovery_endpoints_must_be_secure() {
        assert!(endpoint_is_secure("https://id.example.test/authorize"));
        assert!(endpoint_is_secure("http://127.0.0.1:8080/token"));
        assert!(endpoint_is_secure("http://[::1]:8080/token"));
        assert!(endpoint_is_secure("http://localhost:8080/token"));
        assert!(!endpoint_is_secure("http://id.example.test/token"));
        assert!(!endpoint_is_secure(
            "https://user:secret@id.example.test/token"
        ));
        assert!(!endpoint_is_secure(
            "https://id.example.test/token#fragment"
        ));
        assert!(!endpoint_is_secure("ftp://id.example.test/token"));
        assert!(!endpoint_is_secure("not a url"));
    }

    #[test]
    fn device_grants_require_secure_control_free_values() {
        let mut grant = DeviceAuthorizationResponse {
            device_code: "code".to_owned(),
            user_code: "TEST-CODE".to_owned(),
            verification_uri: "https://id.example.test/device".to_owned(),
            verification_uri_complete: None,
            expires_in: 300,
            interval: 5,
        };
        assert!(validate_device_grant(&grant).is_ok());

        grant.verification_uri = "http://id.example.test/device".to_owned();
        assert_eq!(
            validate_device_grant(&grant).unwrap_err(),
            ClientError::OidcDiscoveryFailed
        );

        grant.verification_uri = "https://id.example.test/device".to_owned();
        grant.user_code = "BAD\nCODE".to_owned();
        assert!(validate_device_grant(&grant).is_err());

        grant.user_code = "TEST-CODE".to_owned();
        grant.device_code = String::new();
        assert!(validate_device_grant(&grant).is_err());

        grant.device_code = "code".to_owned();
        grant.verification_uri_complete =
            Some("https://user:secret@id.example.test/device".to_owned());
        assert!(validate_device_grant(&grant).is_err());
    }

    #[test]
    fn computes_the_rfc7636_s256_challenge() {
        // RFC 7636 appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            challenge_for(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generates_random_state_nonce_and_verifier() {
        let first = generate_pkce();
        let second = generate_pkce();
        assert_eq!(first.verifier.len(), 43);
        assert_eq!(first.challenge.len(), 43);
        assert_ne!(first.verifier, second.verifier);
        assert_ne!(random_state(), random_state());
        assert_ne!(random_nonce(), random_nonce());
        assert_eq!(challenge_for(&first.verifier), first.challenge);
    }

    fn discovery() -> Discovery {
        Discovery {
            issuer: "http://127.0.0.1:9".to_owned(),
            authorization_endpoint: "http://127.0.0.1:9/authorize".to_owned(),
            token_endpoint: "http://127.0.0.1:9/token".to_owned(),
            device_authorization_endpoint: Some("http://127.0.0.1:9/device".to_owned()),
        }
    }

    fn config() -> ServerAuthConfig {
        ServerAuthConfig {
            issuer: "http://127.0.0.1:9".to_owned(),
            client_id: "postquay-client".to_owned(),
            scopes: vec!["openid".to_owned(), "profile".to_owned()],
            device_code: true,
        }
    }

    #[test]
    fn builds_the_authorize_url_with_exact_loopback_callback_and_pkce() {
        let flow = BrowserFlow::start(&discovery(), &config()).expect("flow");
        let url = Url::parse(&flow.authorize_url).expect("url");
        let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["client_id"], "postquay-client");
        assert_eq!(params["scope"], "openid profile");
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["state"], flow.state.as_str());
        assert_eq!(params["nonce"], flow.nonce.as_str());
        assert_eq!(params["redirect_uri"], flow.redirect_uri);
        assert!(flow.redirect_uri.starts_with("http://127.0.0.1:"));
        assert!(flow.redirect_uri.ends_with("/callback"));
        assert_eq!(challenge_for(&flow.verifier), params["code_challenge"]);
    }

    #[test]
    fn the_loopback_callback_accepts_the_matching_state_only() {
        let flow = BrowserFlow::start(&discovery(), &config()).expect("flow");
        let redirect = Url::parse(&flow.redirect_uri).expect("redirect");
        let port = redirect.port().expect("port");
        let state = flow.state.clone();
        let waiter = std::thread::spawn(move || flow.wait_for_code());

        let right = format!(
            "GET /callback?code=abc&state={} HTTP/1.1\r\nHost: x\r\n\r\n",
            state.as_str()
        );
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.write_all(right.as_bytes()).expect("write");
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        assert!(response.starts_with("HTTP/1.1 200"));

        let code = waiter.join().expect("join").expect("code");
        assert_eq!(code.as_str(), "abc");
    }

    #[test]
    fn the_loopback_callback_rejects_a_mismatched_state() {
        let flow = BrowserFlow::start(&discovery(), &config()).expect("flow");
        let port = Url::parse(&flow.redirect_uri).unwrap().port().unwrap();
        let waiter = std::thread::spawn(move || flow.wait_for_code());

        let wrong = "GET /callback?code=abc&state=wrong HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.write_all(wrong.as_bytes()).expect("write");
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        assert!(response.starts_with("HTTP/1.1 400"));

        let result = waiter.join().expect("join");
        assert_eq!(
            result.expect_err("state mismatch").code(),
            "oidc_state_mismatch"
        );
    }

    #[test]
    fn the_loopback_callback_reports_denial_and_timeout() {
        let flow = BrowserFlow::start(&discovery(), &config()).expect("flow");
        let port = Url::parse(&flow.redirect_uri).unwrap().port().unwrap();
        let state = flow.state.clone();
        let waiter = std::thread::spawn(move || flow.wait_for_code());
        let denied = format!(
            "GET /callback?error=access_denied&state={} HTTP/1.1\r\nHost: x\r\n\r\n",
            state.as_str()
        );
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.write_all(denied.as_bytes()).expect("write");
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        assert!(response.starts_with("HTTP/1.1 400"));

        let result = waiter.join().expect("join");
        assert_eq!(
            result.expect_err("denied").code(),
            "oidc_device_flow_denied"
        );

        // A flow with no traffic returns the documented timeout at its deadline.
        let idle = BrowserFlow::start(&discovery(), &config()).expect("flow");
        assert_eq!(
            idle.wait_for_code_until(Instant::now())
                .expect_err("timeout")
                .code(),
            "oidc_timeout"
        );
    }

    #[test]
    fn device_poll_responses_map_to_the_documented_states() {
        let response = |status: u16, body: Value| http::HttpResponse {
            status,
            retry_after: None,
            body,
        };

        match poll_action(&response(200, serde_json::json!({"id_token": "compact"}))) {
            PollAction::Token(token) => assert_eq!(token.as_str(), "compact"),
            _ => panic!("expected an ID token"),
        }
        assert!(matches!(
            poll_action(&response(200, serde_json::json!({}))),
            PollAction::Failed
        ));
        assert!(matches!(
            poll_action(&response(
                400,
                serde_json::json!({"error": "authorization_pending"})
            )),
            PollAction::Pending
        ));
        assert!(matches!(
            poll_action(&response(400, serde_json::json!({"error": "slow_down"}))),
            PollAction::SlowDown
        ));
        assert!(matches!(
            poll_action(&response(
                400,
                serde_json::json!({"error": "expired_token"})
            )),
            PollAction::Expired
        ));
        assert!(matches!(
            poll_action(&response(
                400,
                serde_json::json!({"error": "access_denied"})
            )),
            PollAction::Denied
        ));
        assert!(matches!(
            poll_action(&response(400, serde_json::json!({"error": "server_error"}))),
            PollAction::Failed
        ));
    }

    #[test]
    fn device_flow_states_map_to_documented_errors() {
        assert_eq!(
            ClientError::OidcDeviceFlowExpired.code(),
            "oidc_device_flow_expired"
        );
        assert_eq!(
            ClientError::OidcDeviceFlowDenied.code(),
            "oidc_device_flow_denied"
        );
        assert_eq!(
            ClientError::UnsupportedDeviceCode.code(),
            "unsupported_device_code"
        );
        assert_eq!(ClientError::OidcStateMismatch.code(), "oidc_state_mismatch");
    }
}
