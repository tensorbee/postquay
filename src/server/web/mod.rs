//! The server's web application (F-067, F-068).
//!
//! The page itself is a prebuilt React bundle embedded in this program, so the
//! server stays one file with nothing to install beside it. Its API lives under
//! `/web/api` and uses a browser session instead of an access token. The two
//! never mix: a cookie is not accepted on `/v1`, nor a token here.

mod api;
pub mod passkeys;
pub mod passwords;
pub mod sessions;

use crate::server::error::AuthError;
use crate::server::http::{MAX_REQUEST_BODY, REQUEST_TIMEOUT};
use crate::server::people;
use crate::server::{AppState, AuthRuntime};
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use sessions::WebSession;
use std::time::{Duration, Instant};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;
use zeroize::Zeroizing;

const INDEX: &str = include_str!("../../../web/dist/index.html");
const SCRIPT: &[u8] = include_bytes!("../../../web/dist/app.js");
const STYLE: &[u8] = include_bytes!("../../../web/dist/app.css");
const ICON: &[u8] = include_bytes!("../../../web/dist/icon.svg");
const FONT: &[u8] = include_bytes!("../../../web/dist/font.woff2");
const LICENCES: &[u8] = include_bytes!("../../../web/dist/licences.txt");
struct StaticAsset {
    body: &'static [u8],
    kind: &'static str,
    etag: std::sync::OnceLock<HeaderValue>,
}

impl StaticAsset {
    const fn new(body: &'static [u8], kind: &'static str) -> Self {
        Self {
            body,
            kind,
            etag: std::sync::OnceLock::new(),
        }
    }

    fn etag(&self) -> &HeaderValue {
        self.etag.get_or_init(|| {
            use sha2::{Digest, Sha256};
            let tag = format!(
                "\"{}\"",
                URL_SAFE_NO_PAD.encode(&Sha256::digest(self.body)[..12])
            );
            HeaderValue::from_str(&tag).expect("ASCII ETag")
        })
    }
}

static SCRIPT_ASSET: StaticAsset = StaticAsset::new(SCRIPT, "text/javascript");
static STYLE_ASSET: StaticAsset = StaticAsset::new(STYLE, "text/css");
static FONT_ASSET: StaticAsset = StaticAsset::new(FONT, "font/woff2");
static LICENCES_ASSET: StaticAsset = StaticAsset::new(LICENCES, "text/plain; charset=utf-8");
static ICON_ASSET: StaticAsset = StaticAsset::new(ICON, "image/svg+xml");
const INSTALLER: &str = "https://tensorbee.github.io/postquay/install.sh";
const CSRF_HEADER: &str = "x-postquay-csrf";
const SETUP_LIFETIME: Duration = Duration::from_secs(3600);

/// The one-hour code that lets a browser set up a new server. It lives only in
/// memory: a restart makes a new one.
pub struct SetupCode {
    code: Zeroizing<String>,
    expires: Instant,
}

impl SetupCode {
    pub fn new() -> Self {
        Self {
            code: people::new_code(),
            expires: Instant::now() + SETUP_LIFETIME,
        }
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn matches(&self, code: &str) -> bool {
        use subtle::ConstantTimeEq;
        Instant::now() < self.expires && bool::from(self.code.as_bytes().ct_eq(code.as_bytes()))
    }
}

pub fn router(state: &AppState) -> Router<AppState> {
    let limits = |router: Router<AppState>| {
        router
            .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY))
            .layer(TimeoutLayer::with_status_code(
                StatusCode::REQUEST_TIMEOUT,
                REQUEST_TIMEOUT,
            ))
    };
    let session = |router: Router<AppState>| {
        router.route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_session,
        ))
    };
    let origin = |router: Router<AppState>| {
        router.route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_origin,
        ))
    };
    limits(origin(api::open_routes()))
        .merge(limits(origin(session(api::session_routes()))))
        // The live feed stays open, so it has no timeout.
        .merge(session(api::live_routes()))
        // Answers belong to one signed-in person: no cache may keep them.
        .layer(middleware::map_response(async |mut response: Response| {
            let headers = response.headers_mut();
            common_headers(headers);
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }))
        .route("/", get(page))
        .route("/{page}", get(page_or_not_found))
        .route("/channels/{channel}", get(page))
        .route("/fleet", get(page))
        .route("/fleet/{project}", get(page))
        .route("/approve/{approval}", get(page))
        .route("/action-approval/{approval}", get(page))
        .route("/join/{code}", get(join))
        .route("/web/app.js", get(|headers| asset(headers, &SCRIPT_ASSET)))
        .route("/web/app.css", get(|headers| asset(headers, &STYLE_ASSET)))
        .route(
            "/web/font.woff2",
            get(|headers| asset(headers, &FONT_ASSET)),
        )
        .route(
            "/web/licences.txt",
            get(|headers| asset(headers, &LICENCES_ASSET)),
        )
        .route("/web/icon.svg", get(|headers| asset(headers, &ICON_ASSET)))
}

/// Names of the single-segment pages. Everything else is a plain 404, so a
/// mistyped API path is never answered with a web page.
const PAGES: &[&str] = &["setup", "sign-in", "people", "computers", "settings"];

async fn page_or_not_found(path: Path<String>) -> Response {
    if PAGES.contains(&path.0.as_str()) {
        page().await
    } else {
        AuthError::NotFound.into_response()
    }
}

/// The application page. A fresh nonce allows the few styles the interface
/// library adds at run time and nothing else.
async fn page() -> Response {
    let mut random = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut random);
    let nonce = URL_SAFE_NO_PAD.encode(random);
    let policy = format!(
        "default-src 'none'; script-src 'self'; style-src 'self' 'nonce-{nonce}'; \
         img-src 'self'; font-src 'self'; connect-src 'self'; form-action 'none'; \
         base-uri 'none'; frame-ancestors 'none'"
    );
    let mut response = (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX.replace("__NONCE__", &nonce),
    )
        .into_response();
    let headers = response.headers_mut();
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    common_headers(headers);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn common_headers(headers: &mut HeaderMap) {
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (
            HeaderName::from_static("cross-origin-opener-policy"),
            "same-origin",
        ),
        (
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

async fn asset(headers: HeaderMap, asset: &'static StaticAsset) -> Response {
    let tag = asset.etag();
    let known = headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| value.as_bytes() == tag.as_bytes());
    let mut response = if known {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, asset.kind)], asset.body).into_response()
    };
    let headers = response.headers_mut();
    common_headers(headers);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::ETAG, tag.clone());
    response
}

/// One link for a person and a terminal. A browser gets the page; `curl … | sh`
/// gets a script that installs Postquay when needed and connects.
async fn join(
    State(state): State<AppState>,
    Path(code): Path<String>,
    headers: HeaderMap,
) -> Response {
    let wants_page = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"));
    if wants_page {
        return page().await;
    }
    // Both values go into a script, so only the exact expected shapes pass.
    let origin = match state.auth() {
        Some(runtime) => address(&state, &runtime).await,
        None => return AuthError::Internal.into_response(),
    };
    if !people::is_code(&code) || crate::client::validate_origin(&origin).is_err() {
        return AuthError::InviteNotFound.into_response();
    }
    let script = format!(
        r#"#!/bin/sh
# Installs Postquay if it is missing, then connects this computer.
set -eu
main() {{
  link='{origin}/join/{code}'
  if command -v postquay >/dev/null 2>&1; then
    postquay=postquay
  else
    curl -fsSL '{INSTALLER}' | sh -s -- --yes
    postquay="$HOME/.local/bin/postquay"
  fi
  if (exec </dev/tty) 2>/dev/null; then
    "$postquay" connect "$link" </dev/tty
  else
    "$postquay" connect "$link" --yes
  fi
}}
main
"#
    );
    let mut response = (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        script,
    )
        .into_response();
    common_headers(response.headers_mut());
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The address used in links, falling back to the listener for a trial on one
/// computer. `localhost` rather than the number, because browsers refuse
/// passkeys for a bare IP address.
pub(crate) async fn address(state: &AppState, runtime: &AuthRuntime) -> String {
    if let Some(origin) = runtime.public_origin().await {
        return origin;
    }
    local_address(state.listen())
}

pub(crate) fn local_address(listen: std::net::SocketAddr) -> String {
    if listen.ip().is_loopback() || listen.ip().is_unspecified() {
        format!("http://localhost:{}", listen.port())
    } else {
        format!("http://{listen}")
    }
}

/// Refuse a change sent from any page but this server's own. Before setup there
/// is no saved address, so the page must match the address it was loaded from.
async fn require_origin(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if request.method() == Method::GET {
        return next.run(request).await;
    }
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let read = |headers: &HeaderMap, name: HeaderName| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let sent = read(request.headers(), header::ORIGIN);
    let host = read(request.headers(), header::HOST);
    let allowed = match runtime.public_origin().await {
        Some(origin) => sent.as_deref() == Some(origin.as_str()),
        None => sent.is_some_and(|sent| {
            host.is_some_and(|host| {
                sent.strip_prefix("https://")
                    .or_else(|| sent.strip_prefix("http://"))
                    == Some(host.as_str())
            })
        }),
    };
    if !allowed {
        return AuthError::Forbidden.into_response();
    }
    next.run(request).await
}

/// Attach the signed-in person. Every change also needs the page's own token
/// and a passkey or password session; a session opened from the command line only looks.
async fn require_session(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let session = match read_session(&state, request.headers()).await {
        Ok(session) => session,
        Err(error) => return error.into_response(),
    };
    if request.method() != Method::GET {
        let has_token = request
            .headers()
            .get(CSRF_HEADER)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| session.has_csrf(value));
        if !has_token {
            return AuthError::Forbidden.into_response();
        }
        if !session.strong && !request.uri().path().ends_with("/sign-out") {
            return AuthError::PasskeyRequired.into_response();
        }
    }
    request.extensions_mut().insert(session.context.clone());
    request.extensions_mut().insert(session);
    next.run(request).await
}

async fn read_session(state: &AppState, headers: &HeaderMap) -> Result<WebSession, AuthError> {
    let runtime = state.auth().ok_or(AuthError::Internal)?;
    let secure = address(state, &runtime).await.starts_with("https://");
    let cookie = Zeroizing::new(
        cookie(headers, session_cookie(secure))
            .ok_or(AuthError::SignInRequired)?
            .to_owned(),
    );
    let now = state.clock().now();
    runtime
        .read(move |connection| sessions::lookup(connection, &cookie, now))
        .await
}

/// `__Host-` makes the browser itself refuse the cookie without HTTPS or for
/// another host. A trial on `http://localhost` cannot use it.
fn session_cookie(secure: bool) -> &'static str {
    if secure {
        "__Host-postquay"
    } else {
        "postquay"
    }
}

fn csrf_cookie(secure: bool) -> &'static str {
    if secure {
        "__Host-postquay-csrf"
    } else {
        "postquay-csrf"
    }
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(found, _)| *found == name)
        .map(|(_, value)| value)
}

/// The session this browser has now, whoever's it is.
fn current_session(headers: &HeaderMap) -> Option<[u8; 32]> {
    [true, false]
        .into_iter()
        .find_map(|secure| cookie(headers, session_cookie(secure)))
        .map(crate::server::auth::tokens::hash_secret)
}

/// Set or clear both cookies. The page can read only the second one.
fn set_cookies(response: &mut Response, session: &str, csrf: &str, seconds: u64, secure: bool) {
    let flag = if secure { "; Secure" } else { "" };
    for (name, value, hidden) in [
        (session_cookie(secure), session, "; HttpOnly"),
        (csrf_cookie(secure), csrf, ""),
    ] {
        let cookie =
            format!("{name}={value}; Path=/; Max-Age={seconds}; SameSite=Strict{hidden}{flag}");
        if let Ok(cookie) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, cookie);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_one_cookie_among_several() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; postquay=x; postquay-csrf=y"),
        );
        assert_eq!(cookie(&headers, "postquay"), Some("x"));
        assert_eq!(cookie(&headers, "postquay-csrf"), Some("y"));
        assert_eq!(cookie(&headers, "__Host-postquay"), None);
    }

    #[test]
    fn session_cookies_are_hidden_strict_and_secure() {
        let mut response = StatusCode::OK.into_response();
        set_cookies(&mut response, "s", "c", 60, true);
        let cookies: Vec<_> = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(
            cookies,
            [
                "__Host-postquay=s; Path=/; Max-Age=60; SameSite=Strict; HttpOnly; Secure",
                "__Host-postquay-csrf=c; Path=/; Max-Age=60; SameSite=Strict; Secure",
            ]
        );
    }

    #[test]
    fn a_setup_code_matches_only_itself() {
        let setup = SetupCode::new();
        assert!(setup.matches(setup.code()));
        assert!(!setup.matches(&people::new_code()));
    }

    #[test]
    fn the_page_has_a_nonce_placeholder_and_no_inline_script() {
        assert!(INDEX.contains("__NONCE__"));
        assert!(!INDEX.contains("<script>"));
    }

    #[tokio::test]
    async fn static_asset_reuses_precomputed_etag_and_returns_304() {
        let first = SCRIPT_ASSET.etag() as *const HeaderValue;
        let second = SCRIPT_ASSET.etag() as *const HeaderValue;
        assert_eq!(first, second, "ETag must be cached once in OnceLock");
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, SCRIPT_ASSET.etag().clone());
        let response = asset(headers, &SCRIPT_ASSET).await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            response.headers().get(header::ETAG),
            Some(SCRIPT_ASSET.etag())
        );
    }
}
