//! HTTP surface for the server.
//!
//! The router is built from one `ROUTES` table. Classes are `Public` (health),
//! `PreAuth` (exchange, refresh, logout) and `Tenant` (everything
//! else). Every `Tenant` route is wrapped with the session extractor, so it
//! cannot run without a validated access token. Request bodies are capped at
//! 64 KiB, every route has a 10 second timeout except the 1 MiB chunk route
//! (120 s) and the completion route (600 s), and request logs carry only the
//! method, matched route template, status and latency.

use crate::server::AppState;
use crate::server::auth::extractor::require_session;
use crate::server::auth::tokens::{self, IssuedCredentials};
use crate::server::db::WriterError;
use crate::server::error::AuthError;
use crate::server::events::EventError;
use crate::server::is_uuid;
use crate::server::limiter;
use crate::server::people::{self, DeviceInput, KEY_PREFIX};
use crate::server::routes;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::rejection::JsonRejection;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post};
use axum::{Json, Router};
use http_body::{Frame, SizeHint};
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;

pub const MAX_REQUEST_BODY: usize = 128 * 1024;
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A 1 MiB chunk on a link slower than about 70 kbit/s needs more than 10 s.
pub const CHUNK_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Verification and rename may hash a 256 MiB file on a slow disk.
pub const COMPLETION_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
/// The unread request bytes and time spent before an early response is sent.
const DRAIN_LIMIT: usize = 2 * 1024 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_PLATFORM_LENGTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthClass {
    /// Unauthenticated health probes.
    Public,
    /// Authentication exchange routes; no access token required.
    PreAuth,
    /// Every authenticated tenant route. No `Option<OrgContext>`.
    Tenant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handler {
    Livez,
    Readyz,
    Exchange,
    InviteView,
    WebLink,
    Fleet,
    ContentPolicy,
    GithubWebhook,
    Refresh,
    Logout,
    Session,
    Events,
    Org,
    AdminMembersList,
    AdminMembersAdd,
    AdminMemberPatch,
    AdminMemberDelete,
    AdminDeviceRevoke,
    CreateChannel,
    ListChannels,
    ChannelDetail,
    ChannelRoster,
    ChannelEvents,
    ChannelSnapshot,
    ChannelTombstone,
    ChannelJoin,
    CreateInvitation,
    ListChannelInvitations,
    JoinPreview,
    RedeemInvitation,
    CreateSession,
    SessionHeartbeat,
    SessionEnd,
    PatchDevice,
    RenameAgent,
    AssignAgent,
    PublishMessage,
    Decisions,
    PublishSharedTask,
    RequestReview,
    MutateReview,
    ShowReview,
    ReadSharedTasks,
    AppendSharedTask,
    ManageSharedTask,
    MessageReceipt,
    CreateUpload,
    UploadChunk,
    UploadStatus,
    CompleteUpload,
    CancelUpload,
    DownloadAttachment,
    ClaimMessage,
    RenewLease,
    ReleaseLease,
    RecordEffect,
    ResolveEffect,
    CoordinatorRead,
    CoordinatorRequest,
    CoordinatorRelease,
    CoordinatorGrant,
    CoordinatorPolicy,
    CoordinatorLease,
    CoordinatorAcknowledge,
    TransitionPreview,
    TransitionApply,
    DutyCreate,
    CoordinatorOverride,
    AccountLeave,
    LifecyclePreview,
    LifecycleArchive,
    LifecycleRestore,
    LifecycleStatus,
    /// One retention preview ticket (F-044).
    HistoryPreview,
    /// One retention status read (F-044).
    RetentionStatus,
    /// One authorised server history trim request (F-046).
    HistoryTrim,
    /// Grant, update or revoke one standing server retention policy (F-048).
    RetentionPolicy,
    /// Read one standing server retention policy and its on-demand estimate
    /// (F-048).
    RetentionPolicyStatus,
    /// One trim job cancellation (F-046).
    JobCancel,
    /// One member-only retirement feed page (F-047).
    Retirements,
    PurgeApprove,
    PurgeRequest,
    JobStatus,
}

#[derive(Debug, Clone)]
pub struct RouteSpec {
    pub method: Method,
    pub path: &'static str,
    pub auth: AuthClass,
    pub handler: Handler,
}

/// The single route table. Health routes are public; the auth routes are
/// pre-auth; `/v1/session` is a tenant route guarded by the extractor.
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
    RouteSpec {
        method: Method::POST,
        path: "/v1/auth/exchange",
        auth: AuthClass::PreAuth,
        handler: Handler::Exchange,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/auth/invite",
        auth: AuthClass::PreAuth,
        handler: Handler::InviteView,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/auth/web-link",
        auth: AuthClass::Tenant,
        handler: Handler::WebLink,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/content-policy",
        auth: AuthClass::Tenant,
        handler: Handler::ContentPolicy,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/integrations/github/{source}",
        auth: AuthClass::PreAuth,
        handler: Handler::GithubWebhook,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/projects/fleet",
        auth: AuthClass::Tenant,
        handler: Handler::Fleet,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/auth/refresh",
        auth: AuthClass::PreAuth,
        handler: Handler::Refresh,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/auth/logout",
        auth: AuthClass::PreAuth,
        handler: Handler::Logout,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/session",
        auth: AuthClass::Tenant,
        handler: Handler::Session,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/events",
        auth: AuthClass::Tenant,
        handler: Handler::Events,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/org",
        auth: AuthClass::Tenant,
        handler: Handler::Org,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/admin/members",
        auth: AuthClass::Tenant,
        handler: Handler::AdminMembersList,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/members",
        auth: AuthClass::Tenant,
        handler: Handler::AdminMembersAdd,
    },
    RouteSpec {
        method: Method::PATCH,
        path: "/v1/admin/members/{account_id}",
        auth: AuthClass::Tenant,
        handler: Handler::AdminMemberPatch,
    },
    RouteSpec {
        method: Method::DELETE,
        path: "/v1/admin/members/{account_id}",
        auth: AuthClass::Tenant,
        handler: Handler::AdminMemberDelete,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/devices/{device_id}/revoke",
        auth: AuthClass::Tenant,
        handler: Handler::AdminDeviceRevoke,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels",
        auth: AuthClass::Tenant,
        handler: Handler::CreateChannel,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels",
        auth: AuthClass::Tenant,
        handler: Handler::ListChannels,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}",
        auth: AuthClass::Tenant,
        handler: Handler::ChannelDetail,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/roster",
        auth: AuthClass::Tenant,
        handler: Handler::ChannelRoster,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/events",
        auth: AuthClass::Tenant,
        handler: Handler::ChannelEvents,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/snapshot",
        auth: AuthClass::Tenant,
        handler: Handler::ChannelSnapshot,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/tombstone",
        auth: AuthClass::Tenant,
        handler: Handler::ChannelTombstone,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/retirements",
        auth: AuthClass::Tenant,
        handler: Handler::Retirements,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/join",
        auth: AuthClass::Tenant,
        handler: Handler::ChannelJoin,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/invitations",
        auth: AuthClass::Tenant,
        handler: Handler::CreateInvitation,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/invitations",
        auth: AuthClass::Tenant,
        handler: Handler::ListChannelInvitations,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/join-preview",
        auth: AuthClass::Tenant,
        handler: Handler::JoinPreview,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/invitations/redeem",
        auth: AuthClass::Tenant,
        handler: Handler::RedeemInvitation,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/sessions",
        auth: AuthClass::Tenant,
        handler: Handler::CreateSession,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/sessions/{session_id}/heartbeat",
        auth: AuthClass::Tenant,
        handler: Handler::SessionHeartbeat,
    },
    RouteSpec {
        method: Method::DELETE,
        path: "/v1/sessions/{session_id}",
        auth: AuthClass::Tenant,
        handler: Handler::SessionEnd,
    },
    RouteSpec {
        method: Method::PATCH,
        path: "/v1/devices/{device_id}",
        auth: AuthClass::Tenant,
        handler: Handler::PatchDevice,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/agents/{agent_id}/rename",
        auth: AuthClass::Tenant,
        handler: Handler::RenameAgent,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/agents/{agent_id}/assign",
        auth: AuthClass::Tenant,
        handler: Handler::AssignAgent,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/messages",
        auth: AuthClass::Tenant,
        handler: Handler::PublishMessage,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/decisions",
        auth: AuthClass::Tenant,
        handler: Handler::Decisions,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/task-memory",
        auth: AuthClass::Tenant,
        handler: Handler::PublishSharedTask,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/reviews",
        auth: AuthClass::Tenant,
        handler: Handler::RequestReview,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/reviews/actions",
        auth: AuthClass::Tenant,
        handler: Handler::MutateReview,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/reviews",
        auth: AuthClass::Tenant,
        handler: Handler::ShowReview,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/task-memory",
        auth: AuthClass::Tenant,
        handler: Handler::ReadSharedTasks,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/task-memory/{task_id}/updates",
        auth: AuthClass::Tenant,
        handler: Handler::AppendSharedTask,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/task-memory/{task_id}/lifecycle",
        auth: AuthClass::Tenant,
        handler: Handler::ManageSharedTask,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/messages/{message_id}/claim",
        auth: AuthClass::Tenant,
        handler: Handler::ClaimMessage,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/leases/{lease_id}/renew",
        auth: AuthClass::Tenant,
        handler: Handler::RenewLease,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/leases/{lease_id}/release",
        auth: AuthClass::Tenant,
        handler: Handler::ReleaseLease,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/leases/{lease_id}/effects",
        auth: AuthClass::Tenant,
        handler: Handler::RecordEffect,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/effects/{effect_id}/resolve",
        auth: AuthClass::Tenant,
        handler: Handler::ResolveEffect,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/operations/{operation_id}",
        auth: AuthClass::Tenant,
        handler: Handler::MessageReceipt,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/coordination",
        auth: AuthClass::Tenant,
        handler: Handler::CoordinatorRead,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/coordination/request",
        auth: AuthClass::Tenant,
        handler: Handler::CoordinatorRequest,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/coordination/release",
        auth: AuthClass::Tenant,
        handler: Handler::CoordinatorRelease,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/coordination/grant",
        auth: AuthClass::Tenant,
        handler: Handler::CoordinatorGrant,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/coordination/policy",
        auth: AuthClass::Tenant,
        handler: Handler::CoordinatorPolicy,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/coordination/lease",
        auth: AuthClass::Tenant,
        handler: Handler::CoordinatorLease,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/coordination/acknowledge",
        auth: AuthClass::Tenant,
        handler: Handler::CoordinatorAcknowledge,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/transitions/preview",
        auth: AuthClass::Tenant,
        handler: Handler::TransitionPreview,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/transitions",
        auth: AuthClass::Tenant,
        handler: Handler::TransitionApply,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/transitions/override",
        auth: AuthClass::Tenant,
        handler: Handler::CoordinatorOverride,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/account-leave",
        auth: AuthClass::Tenant,
        handler: Handler::AccountLeave,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/channels/{channel_id}/preview",
        auth: AuthClass::Tenant,
        handler: Handler::LifecyclePreview,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/channels/{channel_id}/archive",
        auth: AuthClass::Tenant,
        handler: Handler::LifecycleArchive,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/channels/{channel_id}/restore",
        auth: AuthClass::Tenant,
        handler: Handler::LifecycleRestore,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/admin/channels/{channel_id}/lifecycle",
        auth: AuthClass::Tenant,
        handler: Handler::LifecycleStatus,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/channels/{channel_id}/history/preview",
        auth: AuthClass::Tenant,
        handler: Handler::HistoryPreview,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/admin/channels/{channel_id}/retention",
        auth: AuthClass::Tenant,
        handler: Handler::RetentionStatus,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/channels/{channel_id}/history/trim",
        auth: AuthClass::Tenant,
        handler: Handler::HistoryTrim,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/channels/{channel_id}/retention/policy",
        auth: AuthClass::Tenant,
        handler: Handler::RetentionPolicy,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/admin/channels/{channel_id}/retention/policy",
        auth: AuthClass::Tenant,
        handler: Handler::RetentionPolicyStatus,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/jobs/{job_id}/cancel",
        auth: AuthClass::Tenant,
        handler: Handler::JobCancel,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/channels/{channel_id}/purge/approve",
        auth: AuthClass::Tenant,
        handler: Handler::PurgeApprove,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/admin/channels/{channel_id}/purge",
        auth: AuthClass::Tenant,
        handler: Handler::PurgeRequest,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/admin/jobs/{job_id}",
        auth: AuthClass::Tenant,
        handler: Handler::JobStatus,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/duties",
        auth: AuthClass::Tenant,
        handler: Handler::DutyCreate,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/channels/{channel_id}/uploads",
        auth: AuthClass::Tenant,
        handler: Handler::CreateUpload,
    },
    RouteSpec {
        method: Method::PATCH,
        path: "/v1/uploads/{upload_id}",
        auth: AuthClass::Tenant,
        handler: Handler::UploadChunk,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/uploads/{upload_id}",
        auth: AuthClass::Tenant,
        handler: Handler::UploadStatus,
    },
    RouteSpec {
        method: Method::POST,
        path: "/v1/uploads/{upload_id}/complete",
        auth: AuthClass::Tenant,
        handler: Handler::CompleteUpload,
    },
    RouteSpec {
        method: Method::DELETE,
        path: "/v1/uploads/{upload_id}",
        auth: AuthClass::Tenant,
        handler: Handler::CancelUpload,
    },
    RouteSpec {
        method: Method::GET,
        path: "/v1/channels/{channel_id}/messages/{message_id}/attachments/{attachment_index}",
        auth: AuthClass::Tenant,
        handler: Handler::DownloadAttachment,
    },
];

/// The timeout of one route. The chunk and completion routes are sized for
/// their worst case; every other route keeps the 10 s JSON budget.
pub fn route_timeout(route: &RouteSpec) -> Duration {
    match route.handler {
        Handler::UploadChunk => CHUNK_REQUEST_TIMEOUT,
        Handler::CompleteUpload => COMPLETION_REQUEST_TIMEOUT,
        _ => REQUEST_TIMEOUT,
    }
}

pub fn router(state: AppState) -> Router {
    // The chunk route has its own 1 MiB body limit (S5-R1); every other route
    // keeps the 128 KiB JSON request cap. The split keeps the exemption local
    // to one route instead of weakening a global cap. The timeout layer is
    // applied per route so the chunk and completion routes can exceed 10 s
    // without exempting every other route.
    let mut limited = Router::new();
    let mut chunk = Router::new();
    for route in ROUTES {
        let method = method_router(route);
        let method = if route.auth == AuthClass::Tenant {
            method.layer(middleware::from_fn_with_state(
                state.clone(),
                require_session,
            ))
        } else {
            method
        };
        let timeout =
            TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, route_timeout(route));
        let is_chunk = route.path == "/v1/uploads/{upload_id}" && route.method == Method::PATCH;
        // The timeout is the outermost layer so it covers body reads and the
        // handler, including the completion route's blocking hash.
        if is_chunk {
            chunk = chunk.route(
                route.path,
                method
                    .layer::<RequestBodyLimitLayer, std::convert::Infallible>(
                        RequestBodyLimitLayer::new(crate::server::uploads::MAX_CHUNK_BYTES + 4096),
                    )
                    .layer::<TimeoutLayer, std::convert::Infallible>(timeout),
            );
        } else {
            limited = limited.route(
                route.path,
                method
                    .layer::<RequestBodyLimitLayer, std::convert::Infallible>(
                        RequestBodyLimitLayer::new(MAX_REQUEST_BODY),
                    )
                    .layer::<TimeoutLayer, std::convert::Infallible>(timeout),
            );
        }
    }
    limited
        .merge(chunk)
        .merge(crate::server::web::router(&state))
        .with_state(state)
        .layer(middleware::from_fn(drain_unread_body))
        .layer(middleware::from_fn(log_requests))
}

/// A request body that stays readable after a handler has dropped it.
struct SharedBody(Arc<Mutex<Body>>);

impl HttpBody for SharedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let mut body = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Pin::new(&mut *body).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        let body = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let body = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        body.size_hint()
    }
}

/// Read what a refused request is still sending before answering it. Closing a
/// connection with unread bytes resets it, and a macOS client then discards the
/// response: a 401 or 413 would look like a lost connection. Bytes and time are
/// bounded, so a larger or slower body still gets the reset.
async fn drain_unread_body(request: Request, next: Next) -> Response {
    if request.body().is_end_stream() {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let shared = Arc::new(Mutex::new(body));
    let request = Request::from_parts(parts, Body::new(SharedBody(Arc::clone(&shared))));
    let response = next.run(request).await;
    let mut rest = SharedBody(shared);
    let drain = async {
        let mut drained = 0usize;
        while drained <= DRAIN_LIMIT && !rest.is_end_stream() {
            match rest.frame().await {
                Some(Ok(frame)) => drained += frame.data_ref().map_or(0, Bytes::len),
                _ => break,
            }
        }
    };
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, drain).await;
    response
}

/// Build the method router for one route table entry.
fn method_router(route: &RouteSpec) -> MethodRouter<AppState> {
    match (route.method.clone(), route.handler) {
        (Method::GET, Handler::Livez) => get(livez),
        (Method::GET, Handler::Readyz) => get(readyz),
        (Method::POST, Handler::Exchange) => post(exchange),
        (Method::POST, Handler::InviteView) => post(invite_view),
        (Method::POST, Handler::WebLink) => post(web_link),
        (Method::POST, Handler::Fleet) => post(crate::server::fleet::command),
        (Method::POST, Handler::GithubWebhook) => post(crate::server::github_bridge::webhook),
        (Method::POST, Handler::ContentPolicy) => post(crate::server::content_policy::command),
        (Method::POST, Handler::Refresh) => post(refresh),
        (Method::POST, Handler::Logout) => post(logout),
        (Method::GET, Handler::Session) => get(routes::org::session),
        (Method::GET, Handler::Events) => get(crate::server::stream::events),
        (Method::GET, Handler::Org) => get(routes::org::org),
        (Method::GET, Handler::AdminMembersList) => get(routes::admin::list_members),
        (Method::POST, Handler::AdminMembersAdd) => post(routes::admin::add_member),
        (Method::PATCH, Handler::AdminMemberPatch) => patch(routes::admin::patch_member),
        (Method::DELETE, Handler::AdminMemberDelete) => delete(routes::admin::delete_member),
        (Method::POST, Handler::AdminDeviceRevoke) => post(routes::admin::revoke_device),
        (Method::POST, Handler::CreateChannel) => post(routes::channels::create_channel),
        (Method::GET, Handler::ListChannels) => get(routes::channels::list_channels),
        (Method::GET, Handler::ChannelDetail) => get(routes::channels::channel_detail),
        (Method::GET, Handler::ChannelRoster) => get(routes::channels::roster),
        (Method::GET, Handler::ChannelEvents) => get(routes::channels::events),
        (Method::GET, Handler::ChannelSnapshot) => get(routes::channels::snapshot),
        (Method::GET, Handler::ChannelTombstone) => get(routes::channels::tombstone),
        (Method::GET, Handler::Retirements) => get(routes::retention::retirements),
        (Method::POST, Handler::ChannelJoin) => post(routes::channels::join),
        (Method::POST, Handler::CreateInvitation) => post(routes::invitations::create_invitation),
        (Method::GET, Handler::ListChannelInvitations) => {
            get(routes::invitations::list_invitations)
        }
        (Method::POST, Handler::JoinPreview) => post(routes::invitations::join_preview),
        (Method::POST, Handler::RedeemInvitation) => post(routes::invitations::redeem),
        (Method::POST, Handler::CreateSession) => post(routes::sessions::create_session),
        (Method::POST, Handler::SessionHeartbeat) => post(routes::sessions::heartbeat),
        (Method::DELETE, Handler::SessionEnd) => delete(routes::sessions::end_session),
        (Method::PATCH, Handler::PatchDevice) => patch(routes::sessions::patch_device),
        (Method::POST, Handler::RenameAgent) => post(routes::sessions::rename_agent),
        (Method::POST, Handler::AssignAgent) => post(routes::sessions::assign_agent),
        (Method::POST, Handler::PublishMessage) => post(routes::messages::publish),
        (Method::POST, Handler::Decisions) => post(crate::server::decisions::command),
        (Method::POST, Handler::MutateReview) => post(routes::reviews::mutate),
        (Method::POST, Handler::RequestReview) => post(routes::reviews::request),
        (Method::GET, Handler::ShowReview) => get(routes::reviews::show),
        (Method::POST, Handler::PublishSharedTask) => post(routes::shared_tasks::publish),
        (Method::GET, Handler::ReadSharedTasks) => get(routes::shared_tasks::page),
        (Method::POST, Handler::AppendSharedTask) => post(routes::shared_tasks::append),
        (Method::POST, Handler::ManageSharedTask) => post(routes::shared_tasks::manage),
        (Method::GET, Handler::MessageReceipt) => get(routes::messages::receipt),
        (Method::POST, Handler::ClaimMessage) => post(routes::claims::claim),
        (Method::POST, Handler::RenewLease) => post(routes::claims::renew),
        (Method::POST, Handler::ReleaseLease) => post(routes::claims::release),
        (Method::POST, Handler::RecordEffect) => post(routes::claims::record_effect),
        (Method::POST, Handler::ResolveEffect) => post(routes::claims::resolve_effect),
        (Method::GET, Handler::CoordinatorRead) => get(routes::coordination::read),
        (Method::POST, Handler::CoordinatorRequest) => post(routes::coordination::request),
        (Method::POST, Handler::CoordinatorRelease) => post(routes::coordination::release),
        (Method::POST, Handler::CoordinatorGrant) => post(routes::coordination::grant),
        (Method::POST, Handler::CoordinatorPolicy) => post(routes::coordination::policy),
        (Method::POST, Handler::CoordinatorLease) => post(routes::coordination::lease),
        (Method::POST, Handler::CoordinatorAcknowledge) => post(routes::coordination::acknowledge),
        (Method::POST, Handler::TransitionPreview) => post(routes::transitions::preview),
        (Method::POST, Handler::TransitionApply) => post(routes::transitions::apply),
        (Method::POST, Handler::DutyCreate) => post(routes::transitions::create_duty),
        (Method::POST, Handler::CoordinatorOverride) => {
            post(routes::transitions::override_proposal)
        }
        (Method::POST, Handler::AccountLeave) => post(routes::channels::account_leave),
        (Method::POST, Handler::LifecyclePreview) => post(routes::lifecycle::preview),
        (Method::POST, Handler::LifecycleArchive) => post(routes::lifecycle::archive),
        (Method::POST, Handler::LifecycleRestore) => post(routes::lifecycle::restore),
        (Method::GET, Handler::LifecycleStatus) => get(routes::lifecycle::status),
        (Method::POST, Handler::HistoryPreview) => post(routes::retention::preview),
        (Method::GET, Handler::RetentionStatus) => get(routes::retention::status),
        (Method::POST, Handler::HistoryTrim) => post(routes::retention::trim),
        (Method::POST, Handler::RetentionPolicy) => post(routes::retention::policy),
        (Method::GET, Handler::RetentionPolicyStatus) => get(routes::retention::policy_status),
        (Method::POST, Handler::JobCancel) => post(routes::retention::cancel),
        (Method::POST, Handler::PurgeApprove) => post(routes::lifecycle::purge_approve),
        (Method::POST, Handler::PurgeRequest) => post(routes::lifecycle::purge),
        (Method::GET, Handler::JobStatus) => get(routes::lifecycle::job_status),
        (Method::POST, Handler::CreateUpload) => post(routes::uploads::create_upload),
        (Method::PATCH, Handler::UploadChunk) => patch(routes::uploads::upload_chunk),
        (Method::GET, Handler::UploadStatus) => get(routes::uploads::upload_status),
        (Method::POST, Handler::CompleteUpload) => post(routes::uploads::complete_upload),
        (Method::DELETE, Handler::CancelUpload) => delete(routes::uploads::cancel_upload),
        (Method::GET, Handler::DownloadAttachment) => get(routes::uploads::download_attachment),
        _ => MethodRouter::new(),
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

/// What a computer presents to get its first credential. An invite says which
/// computer it connects; a script key already belongs to one.
enum Exchange {
    Invite(zeroize::Zeroizing<String>, DeviceInput),
    Key(zeroize::Zeroizing<String>),
}

/// Trade an invite or a script key for credentials. A wrong one counts against
/// the caller's address; neither is ever logged or echoed.
async fn exchange(
    State(state): State<AppState>,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidRequest.into_response(),
    };
    let source = limiter::source(&extensions, &headers);
    if state.limiter().is_blocked(&source) {
        return AuthError::TooManyAttempts.into_response();
    }
    let body = match parse_exchange(&value) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    // The parsed body owns zeroizing copies; release the raw JSON early.
    drop(value);

    // Asked again and again, a secret that is over must not hold up the writes of
    // others. The writer checks it once more.
    let body = std::sync::Arc::new(body);
    let asked = body.clone();
    let now = state.clock().now();
    let open = runtime
        .read(move |connection| match &*asked {
            Exchange::Invite(code, _) => {
                people::connecting_invite(connection, code, now).map(|_| ())
            }
            Exchange::Key(key) => people::open_key(connection, key, now).map(|_| ()),
        })
        .await;
    if let Err(error) = open
        && error != AuthError::Internal
    {
        if matches!(error, AuthError::InviteNotFound | AuthError::InvalidToken) {
            state.limiter().failed(source);
        }
        return error.into_response();
    }

    let lifetimes = runtime.lifetimes();
    let result = runtime
        .writer
        .run(move |connection, now| match &*body {
            Exchange::Invite(code, device) => {
                people::redeem_invite(connection, code, device, lifetimes, now)
            }
            Exchange::Key(key) => people::exchange_key(connection, key, lifetimes, now),
        })
        .await;
    match result {
        Ok(Ok(credentials)) => Json(credentials_json(&credentials)).into_response(),
        Ok(Err(error)) => {
            if matches!(error, AuthError::InviteNotFound | AuthError::InvalidToken) {
                state.limiter().failed(source);
            }
            error.into_response()
        }
        Err(error) => writer_error_response(error),
    }
}

/// Say what a link is for without using it up.
pub(crate) async fn invite_view(
    State(state): State<AppState>,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let source = limiter::source(&extensions, &headers);
    if state.limiter().is_blocked(&source) {
        return AuthError::TooManyAttempts.into_response();
    }
    let code = match &payload {
        Ok(Json(value)) => value
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.get("invite"))
            .and_then(Value::as_str)
            .map(|code| zeroize::Zeroizing::new(code.to_owned())),
        Err(_) => None,
    };
    let Some(code) = code else {
        return AuthError::InvalidPayload.into_response();
    };
    let now = state.clock().now();
    match runtime
        .read(move |connection| people::view_invite(connection, &code, now))
        .await
    {
        Ok(invite) => Json(json!({
            "organisation": invite.org_name,
            "organisation_id": invite.org_id,
            "name": invite.name,
            "handle": invite.handle,
            "purpose": invite.purpose.as_str(),
            "expires_at": invite.expires_at,
            "connects": invite.connects,
            "adds_passkey": invite.adds_passkey,
        }))
        .into_response(),
        Err(error) => {
            if error == AuthError::InviteNotFound {
                state.limiter().failed(source);
            }
            error.into_response()
        }
    }
}

/// A one-use link that opens the web app as this computer's person.
async fn web_link(
    State(state): State<AppState>,
    axum::Extension(context): axum::Extension<crate::server::context::AuthContext>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let address = crate::server::web::address(&state, &runtime).await;
    let created = runtime
        .writer
        .run(move |connection, now| {
            crate::server::web::sessions::create_link(connection, &context, now)
        })
        .await;
    match created {
        // The code follows `#`, so it never reaches a server or proxy log.
        Ok(Ok(code)) => {
            Json(json!({ "url": format!("{address}/sign-in#{}", code.as_str()) })).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(error) => writer_error_response(error),
    }
}

/// The refresh secret of a request, and the answer when it changes nothing. A
/// flood of made-up or long revoked ones must not keep everybody else's changes
/// waiting.
async fn checked_secret<T: Send + 'static>(
    state: &AppState,
    runtime: &crate::server::AuthRuntime,
    value: &Value,
    settled: fn(&rusqlite::Connection, &str, std::time::SystemTime) -> Result<Option<T>, AuthError>,
) -> Result<(zeroize::Zeroizing<String>, Option<T>), AuthError> {
    let secret = parse_secret(value, "refresh_secret", tokens::REFRESH_TOKEN_PREFIX)
        .ok_or(AuthError::InvalidPayload)?;
    let asked = secret.clone();
    let now = state.clock().now();
    let answer = runtime
        .read(move |connection| settled(connection, &asked, now))
        .await;
    // Without an answer the writer decides.
    Ok((secret, answer.unwrap_or(None)))
}

async fn refresh(
    State(state): State<AppState>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidRequest.into_response(),
    };
    let secret = match checked_secret(&state, &runtime, &value, tokens::settled_refresh).await {
        Ok((secret, None)) => secret,
        Ok((_, Some(error))) | Err(error) => return error.into_response(),
    };
    drop(value);

    let receiver = match runtime.writer.try_refresh(
        secret,
        runtime.config.access_token_ttl,
        runtime.config.refresh_token_ttl,
    ) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(credentials)) => Json(credentials_json(&credentials)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

async fn logout(
    State(state): State<AppState>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidRequest.into_response(),
    };
    let secret = match checked_secret(&state, &runtime, &value, tokens::settled_logout).await {
        Ok((secret, None)) => secret,
        Ok((_, Some(Ok(())))) => return Json(json!({ "revoked": true })).into_response(),
        Ok((_, Some(Err(error)))) | Err(error) => return error.into_response(),
    };
    drop(value);

    let receiver = match runtime.writer.try_logout(secret) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(())) => Json(json!({ "revoked": true })).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

fn parse_exchange(value: &Value) -> Result<Exchange, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object
        .keys()
        .any(|key| !["invite", "key", "device"].contains(&key.as_str()))
    {
        return Err(AuthError::InvalidPayload);
    }
    let optional_str = |name: &str| match object.get(name) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(AuthError::InvalidPayload),
    };
    let code = match (optional_str("invite")?, optional_str("key")?) {
        (Some(code), None) if people::is_code(code) => zeroize::Zeroizing::new(code.to_owned()),
        (None, Some(key))
            if tokens::is_well_formed(key, KEY_PREFIX) && !object.contains_key("device") =>
        {
            return Ok(Exchange::Key(zeroize::Zeroizing::new(key.to_owned())));
        }
        _ => return Err(AuthError::InvalidPayload),
    };

    let device = object
        .get("device")
        .and_then(Value::as_object)
        .ok_or(AuthError::InvalidPayload)?;
    let device_allowed = ["hostname_label", "platform", "device_id"];
    if device
        .keys()
        .any(|key| !device_allowed.contains(&key.as_str()))
    {
        return Err(AuthError::InvalidPayload);
    }

    let hostname_label = device
        .get("hostname_label")
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or(AuthError::InvalidPayload)?;
    crate::server::sessions::validate_hostname_label(hostname_label)?;
    let hostname_label = hostname_label.to_owned();

    let platform = match device.get("platform") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => {
            if value.is_empty()
                || value.len() > MAX_PLATFORM_LENGTH
                || value.chars().any(char::is_control)
                // The server marks browsers so, which keep no copy of messages.
                || value.trim().eq_ignore_ascii_case(crate::server::web::sessions::BROWSER_PLATFORM)
            {
                return Err(AuthError::InvalidPayload);
            }
            Some(value.clone())
        }
        Some(_) => return Err(AuthError::InvalidPayload),
    };

    let device_id = match device.get("device_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => {
            if !is_uuid(value) {
                return Err(AuthError::InvalidPayload);
            }
            Some(value.clone())
        }
        Some(_) => return Err(AuthError::InvalidPayload),
    };

    Ok(Exchange::Invite(
        code,
        DeviceInput {
            requested_device_id: device_id,
            hostname_label,
            platform,
        },
    ))
}

/// Parse a `{ "<field>": "pqr_..." }` body. Unknown fields and malformed
/// secrets are refused before any database work.
fn parse_secret(value: &Value, field: &str, prefix: &str) -> Option<zeroize::Zeroizing<String>> {
    let object = value.as_object()?;
    if object.len() != 1 || !object.contains_key(field) {
        return None;
    }
    let secret = object.get(field)?.as_str()?;
    if !tokens::is_well_formed(secret, prefix) {
        return None;
    }
    Some(zeroize::Zeroizing::new(secret.to_owned()))
}

fn credentials_json(credentials: &IssuedCredentials) -> Value {
    let mut body = Map::new();
    body.insert(
        "account".into(),
        json!({
            "account_id": credentials.account_id,
            "username": credentials.username,
            "subject": credentials.subject,
            "issuer": credentials.issuer,
        }),
    );
    body.insert(
        "device".into(),
        json!({
            "device_id": credentials.device_id,
            "hostname_label": credentials.hostname_label,
        }),
    );
    body.insert(
        "access_token".into(),
        Value::String((*credentials.access_token).clone()),
    );
    body.insert(
        "access_expires_at".into(),
        Value::String(credentials.access_expires_at.clone()),
    );
    body.insert(
        "refresh_secret".into(),
        Value::String((*credentials.refresh_secret).clone()),
    );
    body.insert(
        "refresh_expires_at".into(),
        Value::String(credentials.refresh_expires_at.clone()),
    );
    if let Some(organisation_id) = &credentials.organisation_id {
        body.insert(
            "organisation_id".into(),
            Value::String(organisation_id.clone()),
        );
        if let Some(organisation_name) = &credentials.organisation_name {
            body.insert(
                "organisation".into(),
                json!({
                    "org_id": organisation_id,
                    "name": organisation_name,
                }),
            );
        }
    }
    Value::Object(body)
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
    use crate::server::auth::AccessTokenReader;
    use crate::server::auth::config::AuthConfig;
    use crate::server::context::AuthContext;
    use crate::server::db::WriterClient;
    use crate::server::test_support::FixedClock;
    use axum::http::Request;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::time::SystemTime;
    use tower::ServiceExt;

    struct NoTokens;

    impl AccessTokenReader for NoTokens {
        fn lookup(
            &self,
            _token_hash: &[u8; 32],
            _now: SystemTime,
        ) -> Result<Option<AuthContext>, AuthError> {
            Ok(None)
        }
    }

    fn state() -> AppState {
        AppState::new(
            "127.0.0.1:0".parse().expect("address"),
            3,
            Arc::new(FixedClock::at(0)),
        )
    }

    fn auth_state() -> AppState {
        state_with_reader(Arc::new(NoTokens))
    }

    fn state_with_reader(reader: Arc<dyn AccessTokenReader>) -> AppState {
        let state = state();
        state.set_auth(crate::server::AuthRuntime {
            config: AuthConfig::default(),
            writer: WriterClient::test_client(),
            reader,
            database: std::path::PathBuf::from("/nonexistent/server.sqlite3"),
            readers: crate::server::db::Readers::new("/nonexistent/server.sqlite3"),
            public_origin: Some("https://comms.example.test".to_owned()),
            lifecycle: crate::server::config::LifecycleConfig::default(),
        });
        state
    }

    fn ready_state() -> AppState {
        let state = auth_state();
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

    fn post(path: &str, body: &str) -> Request<Body> {
        Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap()
    }

    #[test]
    fn an_exchange_names_one_secret_and_only_an_invite_names_a_computer() {
        let code = people::new_code();
        let key = tokens::new_secret(KEY_PREFIX);
        let device = json!({"hostname_label": "synthetic-host", "platform": "linux"});
        assert!(matches!(
            parse_exchange(&json!({"invite": *code, "device": device})),
            Ok(Exchange::Invite(..))
        ));
        assert!(matches!(
            parse_exchange(&json!({"key": *key})),
            Ok(Exchange::Key(_))
        ));
        for body in [
            json!({}),
            json!([]),
            json!({"invite": *code}),
            json!({"invite": "short", "device": device}),
            json!({"invite": *code, "device": {"hostname_label": " "}}),
            json!({"invite": *code, "device": {"hostname_label": "host", "device_id": "x"}}),
            json!({"invite": *code, "device": device, "id_token": "x"}),
            json!({"invite": *code, "key": *key, "device": device}),
            json!({"key": *key, "device": device}),
            json!({"key": "short"}),
        ] {
            assert!(parse_exchange(&body).is_err(), "{body}");
        }
    }

    /// Replace every path parameter with a synthetic UUID so a route can be
    /// exercised without a real target.
    fn concrete_path(path: &str) -> String {
        path.replace("{account_id}", "00000000-0000-4000-8000-000000000001")
            .replace("{device_id}", "00000000-0000-4000-8000-000000000002")
            .replace("{channel_id}", "00000000-0000-4000-8000-000000000003")
            .replace("{agent_id}", "00000000-0000-4000-8000-000000000004")
            .replace("{session_id}", "00000000-0000-4000-8000-000000000005")
            .replace("{message_id}", "00000000-0000-4000-8000-000000000006")
            .replace("{lease_id}", "00000000-0000-4000-8000-000000000007")
            .replace("{effect_id}", "00000000-0000-4000-8000-000000000008")
            .replace("{job_id}", "00000000-0000-4000-8000-000000000009")
            .replace("{attachment_index}", "1")
    }

    fn empty_request(route: &RouteSpec) -> Request<Body> {
        Request::builder()
            .method(route.method.clone())
            .uri(concrete_path(route.path))
            .body(Body::empty())
            .expect("request")
    }

    /// Someone who follows the documents must not end at a 404.
    #[test]
    fn the_documents_name_only_routes_that_exist() {
        let shape = |path: &str| -> Vec<String> {
            path.trim_matches('/')
                .split('/')
                .map(|part| match part.starts_with('{') && !part.contains('|') {
                    true => "{}".to_owned(),
                    false => part.to_owned(),
                })
                .collect()
        };
        let routes: Vec<_> = ROUTES.iter().map(|route| shape(route.path)).collect();
        for text in [
            include_str!("../../README.md"),
            include_str!("../../docs/digitalocean.md"),
            include_str!("../../docs/implementation-notes.md"),
        ] {
            for (start, _) in text.match_indices("/v1/") {
                let path: String = text[start..]
                    .chars()
                    .filter(|letter| *letter != '\\')
                    .take_while(|letter| {
                        letter.is_ascii_alphanumeric() || "/_-{}|".contains(*letter)
                    })
                    .collect();
                let named = shape(path.trim_end_matches('|'));
                let known = routes.iter().any(|route| {
                    route.len() == named.len()
                        && route.iter().zip(&named).all(|(part, name)| {
                            part == name
                                || name
                                    .trim_matches(['{', '}'])
                                    .split('|')
                                    .any(|one| one == part.as_str())
                        })
                });
                assert!(known, "{path}");
            }
        }
    }

    #[test]
    fn every_route_has_an_auth_class_and_only_health_is_public() {
        assert_eq!(ROUTES.len(), 83);
        for route in ROUTES {
            match route.path {
                "/livez" | "/readyz" => assert_eq!(route.auth, AuthClass::Public),
                "/v1/auth/exchange"
                | "/v1/auth/invite"
                | "/v1/auth/refresh"
                | "/v1/auth/logout"
                | "/v1/integrations/github/{source}" => {
                    assert_eq!(route.auth, AuthClass::PreAuth, "{}", route.path)
                }
                "/v1/session"
                | "/v1/events"
                | "/v1/org"
                | "/v1/projects/fleet"
                | "/v1/content-policy"
                | "/v1/admin/members"
                | "/v1/admin/members/{account_id}"
                | "/v1/admin/devices/{device_id}/revoke"
                | "/v1/channels"
                | "/v1/channels/{channel_id}"
                | "/v1/channels/{channel_id}/roster"
                | "/v1/channels/{channel_id}/events"
                | "/v1/channels/{channel_id}/snapshot"
                | "/v1/channels/{channel_id}/tombstone"
                | "/v1/channels/{channel_id}/retirements"
                | "/v1/channels/{channel_id}/join"
                | "/v1/channels/{channel_id}/invitations"
                | "/v1/join-preview"
                | "/v1/invitations/redeem"
                | "/v1/sessions"
                | "/v1/sessions/{session_id}/heartbeat"
                | "/v1/sessions/{session_id}"
                | "/v1/devices/{device_id}"
                | "/v1/channels/{channel_id}/agents/{agent_id}/rename"
                | "/v1/channels/{channel_id}/agents/{agent_id}/assign"
                | "/v1/channels/{channel_id}/messages"
                | "/v1/channels/{channel_id}/decisions"
                | "/v1/channels/{channel_id}/task-memory"
                | "/v1/channels/{channel_id}/reviews"
                | "/v1/channels/{channel_id}/reviews/actions"
                | "/v1/channels/{channel_id}/task-memory/{task_id}/updates"
                | "/v1/channels/{channel_id}/task-memory/{task_id}/lifecycle"
                | "/v1/channels/{channel_id}/messages/{message_id}/claim"
                | "/v1/channels/{channel_id}/leases/{lease_id}/renew"
                | "/v1/channels/{channel_id}/leases/{lease_id}/release"
                | "/v1/channels/{channel_id}/leases/{lease_id}/effects"
                | "/v1/channels/{channel_id}/effects/{effect_id}/resolve"
                | "/v1/operations/{operation_id}"
                | "/v1/channels/{channel_id}/coordination"
                | "/v1/channels/{channel_id}/coordination/request"
                | "/v1/channels/{channel_id}/coordination/release"
                | "/v1/channels/{channel_id}/coordination/grant"
                | "/v1/channels/{channel_id}/coordination/policy"
                | "/v1/channels/{channel_id}/coordination/lease"
                | "/v1/channels/{channel_id}/coordination/acknowledge"
                | "/v1/channels/{channel_id}/transitions/preview"
                | "/v1/channels/{channel_id}/transitions"
                | "/v1/channels/{channel_id}/transitions/override"
                | "/v1/channels/{channel_id}/account-leave"
                | "/v1/admin/channels/{channel_id}/preview"
                | "/v1/admin/channels/{channel_id}/archive"
                | "/v1/admin/channels/{channel_id}/restore"
                | "/v1/admin/channels/{channel_id}/purge/approve"
                | "/v1/admin/channels/{channel_id}/purge"
                | "/v1/admin/jobs/{job_id}"
                | "/v1/admin/channels/{channel_id}/lifecycle"
                | "/v1/admin/channels/{channel_id}/history/preview"
                | "/v1/admin/channels/{channel_id}/history/trim"
                | "/v1/admin/channels/{channel_id}/retention"
                | "/v1/admin/channels/{channel_id}/retention/policy"
                | "/v1/admin/jobs/{job_id}/cancel"
                | "/v1/channels/{channel_id}/duties"
                | "/v1/auth/web-link"
                | "/v1/channels/{channel_id}/uploads"
                | "/v1/uploads/{upload_id}"
                | "/v1/uploads/{upload_id}/complete"
                | "/v1/channels/{channel_id}/messages/{message_id}/attachments/{attachment_index}" =>
                {
                    assert_eq!(route.auth, AuthClass::Tenant, "{}", route.path)
                }
                other => panic!("unclassified route {other}"),
            }
        }
    }

    #[test]
    fn upload_transfer_routes_have_sized_timeouts_and_every_other_route_keeps_ten_seconds() {
        assert_eq!(CHUNK_REQUEST_TIMEOUT, Duration::from_secs(120));
        assert_eq!(COMPLETION_REQUEST_TIMEOUT, Duration::from_secs(600));
        let mut sized = 0;
        for route in ROUTES {
            let timeout = route_timeout(route);
            match route.handler {
                Handler::UploadChunk => {
                    assert_eq!(timeout, CHUNK_REQUEST_TIMEOUT, "{}", route.path);
                    sized += 1;
                }
                Handler::CompleteUpload => {
                    assert_eq!(timeout, COMPLETION_REQUEST_TIMEOUT, "{}", route.path);
                    sized += 1;
                }
                _ => assert_eq!(timeout, REQUEST_TIMEOUT, "{}", route.path),
            }
        }
        assert_eq!(sized, 2, "only the chunk and completion routes are sized");
    }

    #[tokio::test]
    async fn every_tenant_route_returns_401_without_a_token() {
        for route in ROUTES {
            if route.auth != AuthClass::Tenant {
                continue;
            }
            let response = router(ready_state())
                .oneshot(empty_request(route))
                .await
                .expect("response");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{}",
                route.path
            );
            assert_eq!(
                body_json(response).await["error"]["code"],
                "invalid_token",
                "{}",
                route.path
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
    async fn tenant_routes_reject_a_malformed_or_unknown_bearer_token() {
        for token in ["pqa_synthetic", "pqr_wrongprefix"] {
            let response = router(ready_state())
                .oneshot(
                    Request::get("/v1/session")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{token}");
            assert_eq!(body_json(response).await["error"]["code"], "invalid_token");
        }

        // `/v1/events` is now Tenant-class; without a token it is a 401, and a
        // non-upgrade authenticated request is the documented 400.
        let response = router(ready_state())
            .oneshot(Request::get("/v1/events").body(Body::empty()).unwrap())
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // A channel route now exists and is Tenant-class, so a missing token is
        // a 401 rather than the old 404 for an unimplemented path.
        let response = router(ready_state())
            .oneshot(Request::get("/v1/channels").body(Body::empty()).unwrap())
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    struct SomeTokens;

    impl AccessTokenReader for SomeTokens {
        fn lookup(
            &self,
            _token_hash: &[u8; 32],
            _now: SystemTime,
        ) -> Result<Option<AuthContext>, AuthError> {
            use crate::server::context::{OrgContext, OrgKind, OrgRole};
            Ok(Some(AuthContext {
                account_id: "00000000-0000-4000-8000-000000000001".to_owned(),
                device_id: "00000000-0000-4000-8000-000000000002".to_owned(),
                credential_id: "00000000-0000-4000-8000-000000000003".to_owned(),
                token_hash: None,
                expires_at: "2026-01-01T00:15:00Z".to_owned(),
                org: OrgContext {
                    org_id: "00000000-0000-4000-8000-000000000004".to_owned(),
                    name: "Synthetic".to_owned(),
                    role: OrgRole::Member,
                    kind: OrgKind::Human,
                },
            }))
        }
    }

    #[tokio::test]
    async fn an_authenticated_non_upgrade_request_to_the_stream_is_a_400_invalid_request() {
        let state = state_with_reader(Arc::new(SomeTokens));
        state.writer_up().store(true, Ordering::SeqCst);
        state.set_ready();
        let response = router(state)
            .oneshot(
                Request::get("/v1/events")
                    .header("authorization", "Bearer pqa_SYNTHETIC")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["error"]["code"],
            "invalid_request"
        );
    }

    #[tokio::test]
    async fn an_expired_access_token_is_a_401_token_expired_with_the_injected_clock() {
        use crate::server::auth::DbAccessTokenReader;
        use crate::server::test_support::temp_database;

        let (directory, path, connection) = temp_database();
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
                 VALUES (?1, 'https://id.example.test', 'subject-1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![account_id],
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
        let issued = {
            let mut connection = connection;
            crate::server::test_support::connect(
                &mut connection,
                &org_id,
                &account_id,
                None,
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000),
            )
            .expect("exchange")
        };

        let state = AppState::new(
            "127.0.0.1:0".parse().expect("address"),
            3,
            Arc::new(FixedClock::at(2_000)),
        );
        state.set_auth(crate::server::AuthRuntime {
            config: AuthConfig::default(),
            writer: WriterClient::test_client(),
            reader: Arc::new(DbAccessTokenReader::new(crate::server::db::Readers::new(
                &path,
            ))),
            database: path.clone(),
            readers: crate::server::db::Readers::new(&path),
            public_origin: Some("https://comms.example.test".to_owned()),
            lifecycle: crate::server::config::LifecycleConfig::default(),
        });
        state.writer_up().store(true, Ordering::SeqCst);
        state.set_ready();

        let response = router(state)
            .oneshot(
                Request::get("/v1/session")
                    .header(
                        "authorization",
                        format!("Bearer {}", issued.access_token.as_str()),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(body_json(response).await["error"]["code"], "token_expired");
        drop(directory);
    }

    #[tokio::test]
    async fn exchange_rejects_identity_fields_and_unknown_keys() {
        let code = people::new_code();
        let device = json!({"hostname_label": "h"});
        for body in [
            json!({"invite": *code, "device": device, "account_id": "forged"}),
            json!({"invite": *code, "device": device, "username": "forged"}),
            json!({"invite": *code, "device": device, "role": "admin"}),
            json!({"invite": *code, "device": {"hostname_label": "h", "extra": true}}),
            json!({"id_token": "x", "flow": "browser", "device": device}),
        ] {
            let response = router(ready_state())
                .oneshot(post("/v1/auth/exchange", &body.to_string()))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(
                body_json(response).await["error"]["code"],
                "invalid_payload"
            );
        }
    }

    #[tokio::test]
    async fn refresh_and_logout_refuse_malformed_or_extra_fields() {
        for (path, body) in [
            ("/v1/auth/refresh", json!({})),
            ("/v1/auth/refresh", json!({"refresh_secret": "pqa_wrong"})),
            (
                "/v1/auth/refresh",
                json!({"refresh_secret": "pqr_synthetic", "extra": true}),
            ),
            ("/v1/auth/logout", json!({})),
            ("/v1/auth/logout", json!({"refresh_secret": "pqa_wrong"})),
            (
                "/v1/auth/logout",
                json!({"refresh_secret": "pqr_synthetic", "account_id": "x"}),
            ),
        ] {
            let response = router(ready_state())
                .oneshot(post(path, &body.to_string()))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path} {body}");
            assert_eq!(
                body_json(response).await["error"]["code"],
                "invalid_payload"
            );
        }
    }

    #[tokio::test]
    async fn a_missing_writer_is_a_retryable_service_unavailable() {
        let body = json!({"refresh_secret": "pqr_synthetic"});
        let response = router(ready_state())
            .oneshot(post("/v1/auth/refresh", &body.to_string()))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "internal_error");
        assert_eq!(body["error"]["retryable"], true);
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

        let response = router(ready_state())
            .oneshot(post(
                "/v1/auth/refresh",
                r#"{"refresh_secret":"pqr_SECRETREFRESH"}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let logs =
            String::from_utf8(captured.lock().expect("capture lock").clone()).expect("utf-8 logs");
        assert!(
            logs.contains("/livez"),
            "route template is logged: {logs:?}"
        );
        assert!(logs.contains("/v1/auth/refresh"));
        assert!(logs.contains("request"));
        for secret in [
            "SECRET123",
            "SECRET456",
            "SECRET789",
            "SECRETBODY",
            "SECRETREFRESH",
            "token=",
        ] {
            assert!(!logs.contains(secret), "log leaked {secret}: {logs:?}");
        }
    }

    #[test]
    fn parse_exchange_rejects_non_string_secondary_credential_fields() {
        let valid_key = format!("{KEY_PREFIX}{}", "a".repeat(32));
        let valid_invite = "a".repeat(24);
        for body in [
            json!({"key": valid_key, "invite": 123}),
            json!({"key": valid_key, "invite": null}),
            json!({
                "invite": valid_invite,
                "key": 123,
                "device": {"hostname_label": "laptop"}
            }),
            json!({
                "invite": valid_invite,
                "key": true,
                "device": {"hostname_label": "laptop"}
            }),
        ] {
            match parse_exchange(&body) {
                Err(err) => assert_eq!(err, AuthError::InvalidPayload, "{body}"),
                Ok(_) => panic!("expected InvalidPayload for {body}"),
            }
        }
    }

    #[test]
    fn cycle46_parse_exchange_enforces_session_hostname_label_rules() {
        let valid_invite = "A".repeat(24);
        let ok_label = "a".repeat(64);
        let ok_body = json!({
            "invite": valid_invite,
            "device": {"hostname_label": ok_label}
        });
        assert!(parse_exchange(&ok_body).is_ok(), "64-char label must pass");

        for bad_label in [
            "a".repeat(65),
            "laptop\u{202e}txt".to_owned(),
            "laptop\u{2066}spoof".to_owned(),
            "laptop\u{200f}".to_owned(),
        ] {
            let body = json!({
                "invite": valid_invite,
                "device": {"hostname_label": bad_label}
            });
            match parse_exchange(&body) {
                Err(err) => assert_eq!(err, AuthError::InvalidPayload, "{body}"),
                Ok(_) => panic!("expected InvalidPayload for {body}"),
            }
        }
    }
}
