//! HTTP surface for the server.
//!
//! The router is built from one `ROUTES` table. F-018 populates only the
//! public health routes; `PreAuth` and `Tenant` classes are defined now so
//! later stories cannot add an unclassified data route. Request bodies are
//! capped at 64 KiB, every route has a 10 second timeout, and request logs
//! carry only the method, matched route template, status and latency.

use crate::server::AppState;
use crate::server::db::WriterError;
use crate::server::events::EventError;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use axum::{Json, Router};
use serde_json::json;
use std::time::{Duration, Instant};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;

pub const MAX_REQUEST_BODY: usize = 64 * 1024;
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthClass {
    /// Unauthenticated health probes.
    Public,
    /// Authentication exchange routes (F-019).
    #[allow(dead_code)] // Defined now; populated by F-019.
    PreAuth,
    /// Every authenticated tenant route. No `Option<OrgContext>`.
    #[allow(dead_code)] // Defined now; populated by F-019 onward.
    Tenant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handler {
    Livez,
    Readyz,
}

#[derive(Debug, Clone)]
pub struct RouteSpec {
    pub method: Method,
    pub path: &'static str,
    pub auth: AuthClass,
    pub handler: Handler,
}

/// The single route table. Only public health routes exist in F-018; there is
/// no unauthenticated data endpoint.
pub const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        method: Method::GET,
        path: "/livez",
        auth: AuthClass::Public,
        handler: Handler::Livez,
    },
    RouteSpec {
        method: Method::GET,
        path: "/readyz",
        auth: AuthClass::Public,
        handler: Handler::Readyz,
    },
];

pub fn router(state: AppState) -> Router {
    let mut router = Router::new();
    for route in ROUTES {
        // F-018 has only public routes. A future PreAuth or Tenant route must
        // be wrapped with its extractor before this assertion is relaxed.
        debug_assert_eq!(
            route.auth,
            AuthClass::Public,
            "unclassified data route in the F-018 route table"
        );
        router = router.route(route.path, method_router(route));
    }
    router
        .with_state(state)
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .layer(middleware::from_fn(log_requests))
}

/// Build the method router for one route table entry. Only GET health routes
/// exist in F-018; the fallback answers 405 until a later story adds a method.
fn method_router(route: &RouteSpec) -> MethodRouter<AppState> {
    if route.method == Method::GET {
        match route.handler {
            Handler::Livez => get(livez),
            Handler::Readyz => get(readyz),
        }
    } else {
        MethodRouter::new()
    }
}

async fn livez() -> Response {
    Json(json!({ "status": "ok" })).into_response()
}

async fn readyz(State(state): State<AppState>) -> Response {
    use crate::server::Readiness;
    match state.readiness() {
        Readiness::Ready => (StatusCode::OK, Json(json!({ "status": "ready" }))).into_response(),
        Readiness::Starting => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "starting" })),
        )
            .into_response(),
        Readiness::ShuttingDown => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "shutting_down" })),
        )
            .into_response(),
    }
}

/// Structured HTTP error envelope. Descriptions never echo payloads.
pub fn error_response(
    status: StatusCode,
    code: &'static str,
    retryable: bool,
    description: &'static str,
) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "retryable": retryable,
                "description": description,
            }
        })),
    )
        .into_response()
}

/// Map a writer queue or liveness failure to a retryable 503.
#[allow(dead_code)] // Data routes in F-019 onward use this mapping.
pub fn writer_error_response(error: WriterError) -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        error.code(),
        error.retryable(),
        error.description(),
    )
}

/// Map an event append failure to the documented HTTP status.
#[allow(dead_code)] // Data routes in F-019 onward use this mapping.
pub fn event_error_response(error: &EventError) -> Response {
    match error {
        EventError::UnknownChannel => error_response(
            StatusCode::NOT_FOUND,
            error.code(),
            error.retryable(),
            error.description(),
        ),
        EventError::HeadConflict => error_response(
            StatusCode::CONFLICT,
            error.code(),
            error.retryable(),
            error.description(),
        ),
        EventError::Storage(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            error.code(),
            error.retryable(),
            error.description(),
        ),
    }
}

/// Log only method, matched route template, status and latency. Headers,
/// bodies, query strings, tokens and file names are never logged.
async fn log_requests(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned())
        .unwrap_or_else(|| "<unmatched>".to_owned());
    let started = Instant::now();
    let response = next.run(request).await;
    tracing::info!(
        method = %method,
        route = %route,
        status = response.status().as_u16(),
        latency_ms = started.elapsed().as_millis() as u64,
        "request"
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Readiness;
    use crate::server::test_support::FixedClock;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    fn state() -> AppState {
        AppState::new(
            "127.0.0.1:0".parse().expect("address"),
            1,
            Arc::new(FixedClock::at(0)),
        )
    }

    fn ready_state() -> AppState {
        let state = state();
        state.writer_up().store(true, Ordering::SeqCst);
        state.set_ready();
        state
    }

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[test]
    fn route_table_exposes_only_public_health_routes() {
        assert_eq!(ROUTES.len(), 2);
        let paths: Vec<&str> = ROUTES.iter().map(|route| route.path).collect();
        assert_eq!(paths, vec!["/livez", "/readyz"]);
        for route in ROUTES {
            assert_eq!(route.method, Method::GET);
            assert_eq!(
                route.auth,
                AuthClass::Public,
                "no data route may be added without an auth class"
            );
        }
    }

    #[tokio::test]
    async fn livez_is_always_ok() {
        let response = router(state())
            .oneshot(Request::get("/livez").body(Body::empty()).unwrap())
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["status"], "ok");
    }

    #[tokio::test]
    async fn readyz_tracks_starting_ready_and_shutting_down() {
        let state = state();
        let response = router(state.clone())
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body_json(response).await["status"], "starting");

        state.writer_up().store(true, Ordering::SeqCst);
        state.set_ready();
        assert_eq!(state.readiness(), Readiness::Ready);
        let response = router(state.clone())
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["status"], "ready");

        state.writer_up().store(false, Ordering::SeqCst);
        let response = router(state.clone())
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body_json(response).await["status"], "starting");

        state.writer_up().store(true, Ordering::SeqCst);
        state.set_shutting_down();
        let response = router(state)
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body_json(response).await["status"], "shutting_down");
    }

    #[tokio::test]
    async fn no_unauthenticated_data_route_exists() {
        for path in ["/v1/session", "/v1/channels", "/v1/events"] {
            let response = router(ready_state())
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn oversized_requests_are_rejected_before_routing() {
        let response = router(state())
            .oneshot(
                Request::post("/livez")
                    .header("content-length", (MAX_REQUEST_BODY + 1).to_string())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn writer_failures_map_to_retryable_service_unavailable() {
        let response = writer_error_response(WriterError::QueueFull);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "queue_full");
        assert_eq!(body["error"]["retryable"], true);

        let response = writer_error_response(WriterError::WriterDown);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body_json(response).await["error"]["code"], "internal_error");
    }

    #[tokio::test]
    async fn event_failures_map_to_documented_statuses() {
        let response = event_error_response(&EventError::UnknownChannel);
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(response).await["error"]["code"],
            "unknown_channel"
        );

        let response = event_error_response(&EventError::HeadConflict);
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "head_conflict");
        assert_eq!(body["error"]["retryable"], true);

        let response = event_error_response(&EventError::Storage("synthetic".to_owned()));
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body_json(response).await["error"]["code"], "internal_error");
    }

    #[derive(Clone)]
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("capture lock")
                .extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_logs() -> Arc<Mutex<Vec<u8>>> {
        static BUFFER: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
        BUFFER
            .get_or_init(|| {
                let buffer = Arc::new(Mutex::new(Vec::new()));
                let subscriber = tracing_subscriber::fmt()
                    .with_writer(CaptureWriter(Arc::clone(&buffer)))
                    .with_ansi(false)
                    .with_target(false)
                    .without_time()
                    .with_max_level(tracing::Level::INFO)
                    .finish();
                tracing::subscriber::set_global_default(subscriber)
                    .expect("install the test log capture subscriber");
                buffer
            })
            .clone()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_logs_omit_queries_bodies_and_headers() {
        let captured = capture_logs();

        let response = router(ready_state())
            .oneshot(
                Request::get("/livez?token=SECRET123&invite=SECRET456")
                    .header("authorization", "Bearer SECRET789")
                    .body(Body::from("SECRETBODY"))
                    .unwrap(),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);

        let logs =
            String::from_utf8(captured.lock().expect("capture lock").clone()).expect("utf-8 logs");
        assert!(
            logs.contains("/livez"),
            "route template is logged: {logs:?}"
        );
        assert!(logs.contains("request"));
        for secret in [
            "SECRET123",
            "SECRET456",
            "SECRET789",
            "SECRETBODY",
            "token=",
        ] {
            assert!(!logs.contains(secret), "log leaked {secret}: {logs:?}");
        }
    }
}
