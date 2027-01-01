//! Blocking HTTPS client for the Postquay service.
//!
//! `ureq` with rustls. The origin is validated before any call: https, or
//! loopback http for development. Request bodies and responses carry tokens;
//! they are never logged. A transport failure maps to a retryable
//! `service_unavailable`.

use super::ClientError;
use serde_json::{Value, json};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use zeroize::Zeroizing;

pub const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Response cap for every route except the catch-up pages.
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// The events and snapshot pages are bounded by the server's serialized page
/// budget (512 KiB); this leaves room for the response envelope and escaping so
/// a maximal page is never refused by the client.
pub const MAX_PAGE_RESPONSE_BYTES: usize = 1024 * 1024;

/// True for an answer that is not our server's own words but most likely those
/// of a proxy in front of it, while it is starting or busy. Trying again helps.
pub fn from_a_proxy(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502..=504)
}

pub struct HttpResponse {
    pub status: u16,
    pub body: Value,
    /// A parsed `Retry-After` header, in seconds, when the server supplied one.
    pub retry_after: Option<u64>,
}

/// One streamed attachment response's metadata. The body is never buffered
/// whole: the caller receives bounded chunks as they arrive and writes them to
/// the private cache through the file pool (F-029 review, carried into F-030).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadMeta {
    pub status: u16,
    pub content_range: Option<String>,
    pub bytes: u64,
    /// What the server said instead of sending the file, if it was readable.
    pub error: Value,
}

/// The largest attachment the server will stream for one file. The server caps
/// a file at 256 MiB; the extra MiB covers a final chunk. This bounds the total
/// bytes, not the memory: chunks are handed to the sink as they arrive.
pub const MAX_ATTACHMENT_BYTES: u64 = 257 * 1024 * 1024;

fn read_retry_after(response: &ureq::Response) -> Option<u64> {
    response
        .header("retry-after")
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// How long after its last use a connection may be used again. A longer pause
/// may mean that the computer slept or changed networks, and a request on a dead
/// connection would wait for its whole timeout.
const KEEP_CONNECTIONS: Duration = Duration::from_secs(10);

/// An agent and when it was last asked for. An agent keeps its connection open,
/// so a burst of calls needs one TCP and TLS handshake.
type KeptAgent = Mutex<Option<(ureq::Agent, SystemTime)>>;

fn kept_agent(kept: &KeptAgent, now: SystemTime, build: fn() -> ureq::Agent) -> ureq::Agent {
    let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
    // The wall clock, unlike `Instant` on macOS, goes on during sleep.
    let agent = match kept.take() {
        Some((agent, used))
            if now
                .duration_since(used)
                .is_ok_and(|idle| idle < KEEP_CONNECTIONS) =>
        {
            agent
        }
        _ => build(),
    };
    *kept = Some((agent.clone(), now));
    agent
}

fn agent() -> ureq::Agent {
    static KEPT: KeptAgent = Mutex::new(None);
    kept_agent(&KEPT, SystemTime::now(), || {
        // Do not follow redirects: a compromised origin could otherwise replay a
        // POST body (invite, key or refresh secret) to another
        // host. Callers treat a 3xx response as a failed request.
        ureq::AgentBuilder::new()
            .timeout(HTTP_TIMEOUT)
            .redirects(0)
            .build()
    })
}

/// A streaming request agent: no overall request deadline, so a large transfer
/// may take longer than 30 s, with a per-read/write idle timeout and the same
/// connect timeout and redirect policy as `agent()`. The server sizes its chunk
/// route at 120 s and its completion route at 600 s; the client must not cut a
/// transfer at 30 s before the server's own route timeout can answer.
fn streaming_agent() -> ureq::Agent {
    static KEPT: KeptAgent = Mutex::new(None);
    kept_agent(&KEPT, SystemTime::now(), || {
        streaming_agent_with_idle(HTTP_TIMEOUT)
    })
}

/// Read timeout for `POST /v1/uploads/{upload_id}/complete`, matching the
/// server's 600 s completion route budget for hashing/fsyncing up to 256 MiB.
const COMPLETION_READ_TIMEOUT: Duration = Duration::from_secs(605);

fn completion_agent() -> ureq::Agent {
    static KEPT: KeptAgent = Mutex::new(None);
    kept_agent(&KEPT, SystemTime::now(), || {
        streaming_agent_with_idle(COMPLETION_READ_TIMEOUT)
    })
}

fn streaming_agent_with_idle(idle: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(HTTP_TIMEOUT)
        .timeout_read(idle)
        .timeout_write(idle)
        .redirects(0)
        .build()
}

fn read_body(response: ureq::Response) -> Result<Value, ClientError> {
    read_body_with_limit(response, MAX_RESPONSE_BYTES)
}

fn read_body_with_limit(response: ureq::Response, maximum: usize) -> Result<Value, ClientError> {
    let mut buffer = Vec::new();
    let limit = (maximum + 1) as u64;
    use std::io::Read;
    response
        .into_reader()
        .take(limit)
        .read_to_end(&mut buffer)
        .map_err(|_| ClientError::InvalidResponse)?;
    if buffer.len() > maximum {
        return Err(ClientError::InvalidResponse);
    }
    if buffer.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&buffer).map_err(|_| ClientError::InvalidResponse)
}

/// True for a decision that the server did not make: it always gives a code. A
/// proxy that forbids an address, or lost its way to the server, does not.
fn decided_elsewhere(status: u16, body: &Value) -> bool {
    matches!(status, 401 | 403 | 404 | 409 | 410) && server_error_code(body).is_none()
}

/// An answer that is not a success. One from a proxy may be a page for people,
/// which says as much as an empty one: its status counts.
fn refusal(
    status: u16,
    response: ureq::Response,
    maximum: usize,
) -> Result<HttpResponse, ClientError> {
    let retry_after = read_retry_after(&response);
    let body = match read_body_with_limit(response, maximum) {
        Err(_) if from_a_proxy(status) => Value::Null,
        body => body?,
    };
    if decided_elsewhere(status, &body) {
        return Err(ClientError::InvalidResponse);
    }
    Ok(HttpResponse {
        status,
        retry_after,
        body,
    })
}

fn request(method: &str, url: &str, body: Option<&Value>) -> Result<HttpResponse, ClientError> {
    let agent = agent();
    let result = match method {
        "GET" => agent.get(url).call(),
        "POST" => {
            let Some(body) = body else {
                return Err(ClientError::InvalidResponse);
            };
            agent.post(url).send_json(body.clone())
        }
        _ => return Err(ClientError::InvalidResponse),
    };
    match result {
        Ok(response) => {
            let status = response.status();
            Ok(HttpResponse {
                status,
                retry_after: read_retry_after(&response),
                body: read_body(response)?,
            })
        }
        Err(ureq::Error::Status(status, response)) => refusal(status, response, MAX_RESPONSE_BYTES),
        Err(ureq::Error::Transport(_)) => Err(ClientError::ServiceUnavailable),
    }
}

pub fn post_json(url: &str, body: &Value) -> Result<HttpResponse, ClientError> {
    request("POST", url, Some(body))
}

/// `POST /v1/auth/logout` with the refresh secret. The secret is never logged.
pub fn logout(origin: &str, refresh_secret: &str) -> Result<(), ClientError> {
    let response = post_json(
        &format!("{origin}/v1/auth/logout"),
        &json!({ "refresh_secret": refresh_secret }),
    )?;
    match response.status {
        200 => Ok(()),
        401 => Err(ClientError::InvalidToken),
        _ => Err(ClientError::ServiceUnavailable),
    }
}

/// Abstraction over logout so the daemon can be tested without a network.
pub trait AuthHttp: Send + Sync {
    fn logout(&self, origin: &str, refresh_secret: &str) -> Result<(), ClientError>;
}

pub struct UreqAuthHttp;

impl AuthHttp for UreqAuthHttp {
    fn logout(&self, origin: &str, refresh_secret: &str) -> Result<(), ClientError> {
        logout(origin, refresh_secret)
    }
}

/// Ask what an invite is for without using it up.
pub fn invite_preview(origin: &str, code: &str) -> Result<HttpResponse, ClientError> {
    post_json(
        &format!("{origin}/v1/auth/invite"),
        &json!({ "invite": code }),
    )
}

/// Trade an invite or a script key for opaque credentials.
pub fn exchange(origin: &str, body: &Value) -> Result<HttpResponse, ClientError> {
    post_json(&format!("{origin}/v1/auth/exchange"), body)
}

/// Rotate a refresh secret. Retry must not be automatic: a consumed secret is
/// treated as reuse and revokes the device. Used by client tests and F-023.
#[allow(dead_code)]
pub fn refresh(origin: &str, refresh_secret: &str) -> Result<HttpResponse, ClientError> {
    post_json(
        &format!("{origin}/v1/auth/refresh"),
        &json!({ "refresh_secret": refresh_secret }),
    )
}

/// Read the authenticated session. Used by client tests and F-023.
#[allow(dead_code)]
pub fn session(origin: &str, access_token: &str) -> Result<HttpResponse, ClientError> {
    let agent = agent();
    match agent
        .get(&format!("{origin}/v1/session"))
        .set("authorization", &format!("Bearer {access_token}"))
        .call()
    {
        Ok(response) => {
            let status = response.status();
            Ok(HttpResponse {
                status,
                retry_after: read_retry_after(&response),
                body: read_body(response)?,
            })
        }
        Err(ureq::Error::Status(status, response)) => refusal(status, response, MAX_RESPONSE_BYTES),
        Err(ureq::Error::Transport(_)) => Err(ClientError::ServiceUnavailable),
    }
}

/// Parse the credential fields from an exchange or refresh response.
pub struct IssuedCredentials {
    pub account_id: String,
    pub username: Option<String>,
    pub subject: String,
    pub device_id: String,
    pub hostname_label: String,
    pub access_token: Zeroizing<String>,
    pub access_expires_at: String,
    pub refresh_secret: Zeroizing<String>,
    pub refresh_expires_at: String,
    /// The verified organisation pinned by the exchange; never taken from the
    /// request.
    pub organisation_id: Option<String>,
    pub organisation_name: Option<String>,
}

impl std::fmt::Debug for IssuedCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedCredentials")
            .field("account_id", &self.account_id)
            .field("subject", &self.subject)
            .field("device_id", &self.device_id)
            .field("access_expires_at", &self.access_expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .field("access_token", &"<redacted>")
            .field("refresh_secret", &"<redacted>")
            .finish()
    }
}

pub fn parse_credentials(body: &Value) -> Result<IssuedCredentials, ClientError> {
    let account = body.get("account").ok_or(ClientError::InvalidResponse)?;
    let device = body.get("device").ok_or(ClientError::InvalidResponse)?;
    let account_id = account
        .get("account_id")
        .and_then(Value::as_str)
        .ok_or(ClientError::InvalidResponse)?
        .to_owned();
    let username = account
        .get("username")
        .and_then(Value::as_str)
        .filter(|value| !value.chars().any(char::is_control))
        .map(str::to_owned);
    let subject = account
        .get("subject")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && !value.chars().any(char::is_control))
        .ok_or(ClientError::InvalidResponse)?
        .to_owned();
    let device_id = device
        .get("device_id")
        .and_then(Value::as_str)
        .ok_or(ClientError::InvalidResponse)?
        .to_owned();
    let hostname_label = device
        .get("hostname_label")
        .and_then(Value::as_str)
        .ok_or(ClientError::InvalidResponse)?
        .to_owned();
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or(ClientError::InvalidResponse)?;
    let refresh_secret = body
        .get("refresh_secret")
        .and_then(Value::as_str)
        .ok_or(ClientError::InvalidResponse)?;
    let access_expires_at = body
        .get("access_expires_at")
        .and_then(Value::as_str)
        .ok_or(ClientError::InvalidResponse)?
        .to_owned();
    let refresh_expires_at = body
        .get("refresh_expires_at")
        .and_then(Value::as_str)
        .ok_or(ClientError::InvalidResponse)?
        .to_owned();
    let organisation = body.get("organisation");
    let organisation_id = body
        .get("organisation_id")
        .and_then(Value::as_str)
        .or_else(|| {
            organisation
                .and_then(|value| value.get("org_id"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned);
    let organisation_name = organisation
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && !value.chars().any(char::is_control))
        .map(str::to_owned);

    Ok(IssuedCredentials {
        account_id,
        username,
        subject,
        device_id,
        hostname_label,
        access_token: Zeroizing::new(access_token.to_owned()),
        access_expires_at,
        refresh_secret: Zeroizing::new(refresh_secret.to_owned()),
        refresh_expires_at,
        organisation_id,
        organisation_name,
    })
}

/// Extract the server error code from a failed response.
#[allow(dead_code)] // Used by client tests; the CLI maps codes directly.
pub fn server_error_code(body: &Value) -> Option<&str> {
    body.get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
}

/// Remote channel and credential operations used by the daemon. The trait keeps
/// the daemon's journal, isolation and reconciliation paths testable in-process
/// without a network; the production implementation is blocking `ureq`.
pub struct TaskFeedQuery<'a> {
    pub task_id: Option<&'a str>,
    pub after: i64,
    pub include_conflicts: bool,
    pub anchor: Option<(i64, &'a str)>,
}

pub trait RemoteApi: Send + Sync {
    fn manage_shared_task(
        &self,
        _origin: &str,
        _token: &str,
        _channel: &str,
        _task: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn update_shared_task(
        &self,
        _origin: &str,
        _token: &str,
        _channel: &str,
        _task: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn task_memory_capabilities(
        &self,
        _origin: &str,
        _token: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn request_review(
        &self,
        _origin: &str,
        _token: &str,
        _channel: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn mutate_review(
        &self,
        _origin: &str,
        _token: &str,
        _channel: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn list_reviews(
        &self,
        _origin: &str,
        _token: &str,
        _channel: &str,
        _session: &str,
        _after: Option<&str>,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }

    fn show_review(
        &self,
        _origin: &str,
        _token: &str,
        _channel: &str,
        _session: &str,
        _query: &crate::review_local::Query,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn publish_shared_task(
        &self,
        _origin: &str,
        _token: &str,
        _channel: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn fetch_shared_tasks(
        &self,
        _origin: &str,
        _token: &str,
        _channel: &str,
        _session: &str,
        _query: TaskFeedQuery<'_>,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn refresh(&self, origin: &str, refresh_secret: &str) -> Result<HttpResponse, ClientError>;
    fn create_channel(
        &self,
        origin: &str,
        access_token: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError>;
    fn list_channels(&self, origin: &str, access_token: &str) -> Result<HttpResponse, ClientError>;
    fn channel_roster(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
    ) -> Result<HttpResponse, ClientError>;
    fn rename_agent(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _agent_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn assign_agent(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _agent_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn patch_device(
        &self,
        _origin: &str,
        _access_token: &str,
        _device_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn web_link(&self, _origin: &str, _access_token: &str) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn decisions(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn content_policy(
        &self,
        _origin: &str,
        _access_token: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        // In-process implementations supply an empty synthetic tenant unless
        // they exercise a configured policy. The HTTP client always queries it.
        Ok(HttpResponse {
            status: 200,
            body: json!({"organisation": {}, "project": {}}),
            retry_after: None,
        })
    }

    fn fleet(
        &self,
        _origin: &str,
        _access_token: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn join_preview(
        &self,
        origin: &str,
        access_token: &str,
        invite_id: &str,
        secret: &str,
    ) -> Result<HttpResponse, ClientError>;
    fn redeem(
        &self,
        origin: &str,
        access_token: &str,
        invite_id: &str,
        secret: &str,
    ) -> Result<HttpResponse, ClientError>;
    fn create_session(
        &self,
        _origin: &str,
        _access_token: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn heartbeat_session(
        &self,
        _origin: &str,
        _access_token: &str,
        _session_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn end_session(
        &self,
        _origin: &str,
        _access_token: &str,
        _session_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn publish_message(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn fetch_events(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _after_seq: i64,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Read one thread's events through the optional `thread_id` filter (F-045).
    fn fetch_thread_events(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _after_seq: i64,
        _thread_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn fetch_snapshot(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _snapshot_head: Option<i64>,
        _after_seq: i64,
        _generation: Option<i64>,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn fetch_operation(
        &self,
        _origin: &str,
        _access_token: &str,
        _operation_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Read coordination with the caller's receipt for one event in it.
    fn coordination_read_for_event(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        _event_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        self.coordination_read(origin, access_token, channel_id)
    }
    /// Read the receipt of one message this agent sent to this channel.
    fn fetch_message_receipt(
        &self,
        origin: &str,
        access_token: &str,
        _channel_id: &str,
        _agent_id: &str,
        operation_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        self.fetch_operation(origin, access_token, operation_id)
    }
    /// Read one channel's purge tombstone (F-042). A 404 is the uniform answer
    /// for a revoked membership, another organisation or a missing channel.
    fn fetch_tombstone(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Read one bounded retirement feed page (F-047). The route is member-only
    /// and returns IDs and timestamps only. `after_message_id` continues a
    /// revision group that is larger than one page.
    fn fetch_retirements(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _after_revision: i64,
        _after_message_id: Option<&str>,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn claim_message(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _message_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn renew_lease(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _lease_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn release_lease(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _lease_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn record_effect(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _lease_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn resolve_effect(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _effect_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Read the bounded coordination view (F-034).
    fn coordination_read(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// One coordinator mutation. `action` is one of the six fixed route words.
    fn coordination_action(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _action: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Create one expiring transfer preview (F-035).
    fn transition_preview(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Apply one preview (F-035).
    fn transition_apply(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Leave the caller's account from one channel (F-039). The account and
    /// device come from the token; the body carries only the operation ID and
    /// an optional admin transfer target.
    fn account_leave(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Mint one lifecycle preview ticket (F-040).
    fn lifecycle_preview(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Mint one server retention preview ticket (F-044).
    fn history_preview(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Request one authorised server history trim (F-046).
    fn history_trim(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Cancel one trim job (F-046).
    fn history_cancel(
        &self,
        _origin: &str,
        _access_token: &str,
        _job_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Grant, update or revoke one standing server policy (F-048).
    fn history_policy(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Read one standing server policy and its estimate (F-048).
    fn history_policy_status(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Archive one channel (F-040).
    fn lifecycle_archive(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Restore one archived channel (F-040).
    fn lifecycle_restore(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Read one channel's lifecycle status (F-040).
    fn lifecycle_status(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Request one purge job (F-043 over the F-041 route).
    fn lifecycle_purge(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Approve one purge ticket as a second administrator (F-043).
    fn lifecycle_purge_approve(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Read one purge job's durable status (F-041).
    fn job_status(
        &self,
        _origin: &str,
        _access_token: &str,
        _job_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Create one named duty (F-035).
    fn duty_create(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Apply an operator override (F-035).
    fn transition_override(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn reserve_upload(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn upload_chunk(
        &self,
        _origin: &str,
        _access_token: &str,
        _upload_id: &str,
        _offset: u64,
        _bytes: &[u8],
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn upload_status(
        &self,
        _origin: &str,
        _access_token: &str,
        _upload_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn complete_upload(
        &self,
        _origin: &str,
        _access_token: &str,
        _upload_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    fn cancel_upload(
        &self,
        _origin: &str,
        _access_token: &str,
        _upload_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
    /// Stream one committed attachment into `sink` in bounded chunks. The
    /// caller writes each chunk to the cache on the file pool; this method
    /// never holds the whole attachment in memory.
    #[allow(clippy::too_many_arguments)] // The trait mirrors the route parameters.
    fn download_attachment(
        &self,
        _origin: &str,
        _access_token: &str,
        _channel_id: &str,
        _message_id: &str,
        _attachment_index: i64,
        _range: Option<&str>,
        _sink: DownloadSink<'_>,
    ) -> Result<DownloadMeta, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }
}

/// Callback receiving `(http_status, chunk)` while streaming a download.
pub type DownloadSink<'a> = &'a mut dyn FnMut(u16, &[u8]) -> Result<(), ClientError>;

fn bearer_get(url: &str, access_token: &str) -> Result<HttpResponse, ClientError> {
    bearer_get_with_limit(url, access_token, MAX_RESPONSE_BYTES)
}

fn bearer_get_with_limit(
    url: &str,
    access_token: &str,
    maximum: usize,
) -> Result<HttpResponse, ClientError> {
    match agent()
        .get(url)
        .set("authorization", &format!("Bearer {access_token}"))
        .call()
    {
        Ok(response) => {
            let status = response.status();
            Ok(HttpResponse {
                status,
                retry_after: read_retry_after(&response),
                body: read_body_with_limit(response, maximum)?,
            })
        }
        Err(ureq::Error::Status(status, response)) => refusal(status, response, maximum),
        Err(ureq::Error::Transport(_)) => Err(ClientError::ServiceUnavailable),
    }
}

fn bearer_patch(url: &str, access_token: &str, body: &Value) -> Result<HttpResponse, ClientError> {
    match agent()
        .patch(url)
        .set("authorization", &format!("Bearer {access_token}"))
        .send_json(body.clone())
    {
        Ok(response) => {
            let status = response.status();
            Ok(HttpResponse {
                status,
                retry_after: read_retry_after(&response),
                body: read_body(response)?,
            })
        }
        Err(ureq::Error::Status(status, response)) => refusal(status, response, MAX_RESPONSE_BYTES),
        Err(ureq::Error::Transport(_)) => Err(ClientError::ServiceUnavailable),
    }
}

fn bearer_patch_bytes(
    url: &str,
    access_token: &str,
    bytes: &[u8],
) -> Result<HttpResponse, ClientError> {
    // The chunk may take longer than 30 s on a slow pilot link; the server's
    // chunk route allows 120 s. Use the idle-timeout agent so an overall
    // deadline cannot cut a 1 MiB chunk before the server answers.
    match streaming_agent()
        .patch(url)
        .set("authorization", &format!("Bearer {access_token}"))
        .set("content-type", "application/octet-stream")
        .send_bytes(bytes)
    {
        Ok(response) => {
            let status = response.status();
            Ok(HttpResponse {
                status,
                retry_after: read_retry_after(&response),
                body: read_body(response)?,
            })
        }
        Err(ureq::Error::Status(status, response)) => refusal(status, response, MAX_RESPONSE_BYTES),
        Err(ureq::Error::Transport(_)) => Err(ClientError::ServiceUnavailable),
    }
}

fn bearer_download(
    url: &str,
    access_token: &str,
    range: Option<&str>,
    sink: DownloadSink<'_>,
) -> Result<DownloadMeta, ClientError> {
    bearer_download_with(&streaming_agent(), url, access_token, range, sink)
}

fn bearer_download_with(
    agent: &ureq::Agent,
    url: &str,
    access_token: &str,
    range: Option<&str>,
    sink: DownloadSink<'_>,
) -> Result<DownloadMeta, ClientError> {
    let mut request = agent
        .get(url)
        .set("authorization", &format!("Bearer {access_token}"));
    if let Some(range) = range {
        request = request.set("range", range);
    }
    let result = request.call();
    let (status, response) = match result {
        Ok(response) => (response.status(), response),
        Err(ureq::Error::Status(status, response)) => (status, response),
        Err(ureq::Error::Transport(_)) => return Err(ClientError::ServiceUnavailable),
    };
    let content_range = response.header("content-range").map(str::to_owned);
    if !matches!(status, 200 | 206) {
        // An error body is not part of the file, so it never reaches the sink.
        let error = read_body(response).unwrap_or(Value::Null);
        if decided_elsewhere(status, &error) {
            return Err(ClientError::ServiceUnavailable);
        }
        return Ok(DownloadMeta {
            status,
            content_range,
            bytes: 0,
            error,
        });
    }
    // Stream in bounded chunks. A response that exceeds the per-file bound is
    // refused without ever buffering it whole. A read I/O error or an idle
    // timeout is a broken link, not a malformed response: report it retryable
    // so the worker resumes with a Range request from the durable offset.
    let mut reader = response.into_reader();
    let mut buffer = vec![0u8; DOWNLOAD_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let read = std::io::Read::read(&mut reader, &mut buffer)
            .map_err(|_| ClientError::ServiceUnavailable)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_ATTACHMENT_BYTES {
            return Err(ClientError::InvalidResponse);
        }
        sink(status, &buffer[..read])?;
    }
    Ok(DownloadMeta {
        status,
        content_range,
        bytes: total,
        error: Value::Null,
    })
}

/// The bounded network chunk handed to the cache writer.
pub const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;

fn bearer_post(url: &str, access_token: &str, body: &Value) -> Result<HttpResponse, ClientError> {
    bearer_post_with(&agent(), url, access_token, body, MAX_RESPONSE_BYTES)
}

/// The same for an answer that names every item an agent holds.
fn bearer_post_page(
    url: &str,
    access_token: &str,
    body: &Value,
) -> Result<HttpResponse, ClientError> {
    bearer_post_with(&agent(), url, access_token, body, MAX_PAGE_RESPONSE_BYTES)
}

fn bearer_post_with(
    agent: &ureq::Agent,
    url: &str,
    access_token: &str,
    body: &Value,
    maximum: usize,
) -> Result<HttpResponse, ClientError> {
    match agent
        .post(url)
        .set("authorization", &format!("Bearer {access_token}"))
        .send_json(body.clone())
    {
        Ok(response) => {
            let status = response.status();
            Ok(HttpResponse {
                status,
                retry_after: read_retry_after(&response),
                body: read_body_with_limit(response, maximum)?,
            })
        }
        Err(ureq::Error::Status(status, response)) => refusal(status, response, MAX_RESPONSE_BYTES),
        Err(ureq::Error::Transport(_)) => Err(ClientError::ServiceUnavailable),
    }
}

fn bearer_delete(url: &str, access_token: &str) -> Result<HttpResponse, ClientError> {
    match agent()
        .delete(url)
        .set("authorization", &format!("Bearer {access_token}"))
        .call()
    {
        Ok(response) => {
            let status = response.status();
            Ok(HttpResponse {
                status,
                retry_after: read_retry_after(&response),
                body: read_body(response)?,
            })
        }
        Err(ureq::Error::Status(status, response)) => refusal(status, response, MAX_RESPONSE_BYTES),
        Err(ureq::Error::Transport(_)) => Err(ClientError::ServiceUnavailable),
    }
}

pub struct UreqRemoteApi;

impl RemoteApi for UreqRemoteApi {
    fn manage_shared_task(
        &self,
        origin: &str,
        token: &str,
        channel: &str,
        task: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel}/task-memory/{task}/lifecycle"),
            token,
            body,
        )
    }
    fn update_shared_task(
        &self,
        origin: &str,
        token: &str,
        channel: &str,
        task: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel}/task-memory/{task}/updates"),
            token,
            body,
        )
    }
    fn task_memory_capabilities(
        &self,
        origin: &str,
        token: &str,
    ) -> Result<HttpResponse, ClientError> {
        session(origin, token)
    }

    fn request_review(
        &self,
        origin: &str,
        token: &str,
        channel: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel}/reviews"),
            token,
            body,
        )
    }

    fn mutate_review(
        &self,
        origin: &str,
        token: &str,
        channel: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel}/reviews/actions"),
            token,
            body,
        )
    }

    fn list_reviews(
        &self,
        origin: &str,
        token: &str,
        channel: &str,
        session: &str,
        after: Option<&str>,
    ) -> Result<HttpResponse, ClientError> {
        let mut url = format!("{origin}/v1/channels/{channel}/reviews?session_id={session}");
        if let Some(after) = after {
            use std::fmt::Write as _;
            let _ = write!(url, "&after={after}");
        }
        bearer_get_with_limit(&url, token, MAX_PAGE_RESPONSE_BYTES)
    }

    fn show_review(
        &self,
        origin: &str,
        token: &str,
        channel: &str,
        session: &str,
        query: &crate::review_local::Query,
    ) -> Result<HttpResponse, ClientError> {
        let mut url = format!(
            "{origin}/v1/channels/{channel}/reviews?session_id={session}&review_id={}",
            query.review_id
        );
        if let Some(pass) = query.pass {
            use std::fmt::Write as _;
            let _ = write!(url, "&pass={pass}");
        }
        bearer_get_with_limit(&url, token, MAX_PAGE_RESPONSE_BYTES)
    }

    fn publish_shared_task(
        &self,
        origin: &str,
        token: &str,
        channel: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel}/task-memory"),
            token,
            body,
        )
    }

    fn fetch_shared_tasks(
        &self,
        origin: &str,
        token: &str,
        channel: &str,
        session: &str,
        query: TaskFeedQuery<'_>,
    ) -> Result<HttpResponse, ClientError> {
        let after = query.after;
        let mut url = format!(
            "{origin}/v1/channels/{channel}/task-memory?session_id={session}&after={after}"
        );
        if let Some(task) = query.task_id {
            url.push_str("&task_id=");
            url.push_str(task);
        }
        if query.include_conflicts {
            url.push_str("&include_conflicts=true");
        }
        if let Some((order, event_id)) = query.anchor {
            use std::fmt::Write;
            if order <= 0 {
                return Err(ClientError::InvalidResponse);
            }
            let event_id =
                uuid::Uuid::parse_str(event_id).map_err(|_| ClientError::InvalidResponse)?;
            let _ = write!(url, "&anchor_order={order}&anchor_event_id={event_id}");
        }
        let limit = if query.include_conflicts {
            128 * 1024
        } else {
            MAX_RESPONSE_BYTES
        };
        bearer_get_with_limit(&url, token, limit)
    }

    fn refresh(&self, origin: &str, refresh_secret: &str) -> Result<HttpResponse, ClientError> {
        refresh(origin, refresh_secret)
    }

    fn create_channel(
        &self,
        origin: &str,
        access_token: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(&format!("{origin}/v1/channels"), access_token, body)
    }

    fn list_channels(&self, origin: &str, access_token: &str) -> Result<HttpResponse, ClientError> {
        bearer_get_with_limit(
            &format!("{origin}/v1/channels"),
            access_token,
            MAX_PAGE_RESPONSE_BYTES,
        )
    }

    fn channel_roster(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get_with_limit(
            &format!("{origin}/v1/channels/{channel_id}/roster"),
            access_token,
            MAX_PAGE_RESPONSE_BYTES,
        )
    }

    fn rename_agent(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        agent_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/agents/{agent_id}/rename"),
            access_token,
            body,
        )
    }

    fn assign_agent(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        agent_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/agents/{agent_id}/assign"),
            access_token,
            body,
        )
    }

    fn patch_device(
        &self,
        origin: &str,
        access_token: &str,
        device_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_patch(
            &format!("{origin}/v1/devices/{device_id}"),
            access_token,
            body,
        )
    }

    fn web_link(&self, origin: &str, access_token: &str) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/auth/web-link"),
            access_token,
            &json!({}),
        )
    }

    fn decisions(
        &self,
        origin: &str,
        access_token: &str,
        channel: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post_page(
            &format!("{origin}/v1/channels/{channel}/decisions"),
            access_token,
            body,
        )
    }

    fn content_policy(
        &self,
        origin: &str,
        access_token: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post_page(&format!("{origin}/v1/content-policy"), access_token, body)
    }

    fn fleet(
        &self,
        origin: &str,
        access_token: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post_page(&format!("{origin}/v1/projects/fleet"), access_token, body)
    }

    fn join_preview(
        &self,
        origin: &str,
        access_token: &str,
        invite_id: &str,
        secret: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/join-preview"),
            access_token,
            &json!({"invite_id": invite_id, "secret": secret}),
        )
    }

    fn redeem(
        &self,
        origin: &str,
        access_token: &str,
        invite_id: &str,
        secret: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/invitations/redeem"),
            access_token,
            &json!({"invite_id": invite_id, "secret": secret}),
        )
    }

    fn create_session(
        &self,
        origin: &str,
        access_token: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(&format!("{origin}/v1/sessions"), access_token, body)
    }

    fn heartbeat_session(
        &self,
        origin: &str,
        access_token: &str,
        session_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/sessions/{session_id}/heartbeat"),
            access_token,
            &json!({}),
        )
    }

    fn end_session(
        &self,
        origin: &str,
        access_token: &str,
        session_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_delete(&format!("{origin}/v1/sessions/{session_id}"), access_token)
    }

    fn publish_message(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/messages"),
            access_token,
            body,
        )
    }

    fn fetch_events(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        after_seq: i64,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get_with_limit(
            &format!("{origin}/v1/channels/{channel_id}/events?after_seq={after_seq}"),
            access_token,
            MAX_PAGE_RESPONSE_BYTES,
        )
    }

    fn fetch_thread_events(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        after_seq: i64,
        thread_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get_with_limit(
            &format!(
                "{origin}/v1/channels/{channel_id}/events?after_seq={after_seq}&thread_id={thread_id}"
            ),
            access_token,
            MAX_PAGE_RESPONSE_BYTES,
        )
    }

    fn fetch_snapshot(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        snapshot_head: Option<i64>,
        after_seq: i64,
        generation: Option<i64>,
    ) -> Result<HttpResponse, ClientError> {
        let mut url = format!("{origin}/v1/channels/{channel_id}/snapshot?after_seq={after_seq}");
        if let Some(head) = snapshot_head {
            url.push_str(&format!("&snapshot_head={head}"));
        }
        if let Some(generation) = generation {
            url.push_str(&format!("&generation={generation}"));
        }
        bearer_get_with_limit(&url, access_token, MAX_PAGE_RESPONSE_BYTES)
    }

    fn fetch_operation(
        &self,
        origin: &str,
        access_token: &str,
        operation_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get_with_limit(
            &format!("{origin}/v1/operations/{operation_id}"),
            access_token,
            MAX_PAGE_RESPONSE_BYTES,
        )
    }

    fn coordination_read_for_event(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        event_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get(
            &format!("{origin}/v1/channels/{channel_id}/coordination?event_id={event_id}"),
            access_token,
        )
    }

    fn fetch_message_receipt(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        agent_id: &str,
        operation_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get(
            &format!(
                "{origin}/v1/operations/{operation_id}?channel_id={channel_id}&agent_id={agent_id}"
            ),
            access_token,
        )
    }

    fn fetch_tombstone(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get(
            &format!("{origin}/v1/channels/{channel_id}/tombstone"),
            access_token,
        )
    }

    fn fetch_retirements(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        after_revision: i64,
        after_message_id: Option<&str>,
    ) -> Result<HttpResponse, ClientError> {
        let mut url = format!(
            "{origin}/v1/channels/{channel_id}/retirements?after_revision={after_revision}"
        );
        if let Some(message_id) = after_message_id {
            url.push_str(&format!("&after_message_id={message_id}"));
        }
        bearer_get_with_limit(&url, access_token, MAX_PAGE_RESPONSE_BYTES)
    }

    fn claim_message(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        message_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/messages/{message_id}/claim"),
            access_token,
            body,
        )
    }

    fn renew_lease(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        lease_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/leases/{lease_id}/renew"),
            access_token,
            body,
        )
    }

    fn release_lease(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        lease_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/leases/{lease_id}/release"),
            access_token,
            body,
        )
    }

    fn record_effect(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        lease_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/leases/{lease_id}/effects"),
            access_token,
            body,
        )
    }

    fn resolve_effect(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        effect_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/effects/{effect_id}/resolve"),
            access_token,
            body,
        )
    }

    fn coordination_read(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get(
            &format!("{origin}/v1/channels/{channel_id}/coordination"),
            access_token,
        )
    }

    fn coordination_action(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        action: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/coordination/{action}"),
            access_token,
            body,
        )
    }

    fn transition_preview(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post_page(
            &format!("{origin}/v1/channels/{channel_id}/transitions/preview"),
            access_token,
            body,
        )
    }

    fn transition_apply(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post_page(
            &format!("{origin}/v1/channels/{channel_id}/transitions"),
            access_token,
            body,
        )
    }

    fn account_leave(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post_page(
            &format!("{origin}/v1/channels/{channel_id}/account-leave"),
            access_token,
            body,
        )
    }

    fn lifecycle_preview(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/channels/{channel_id}/preview"),
            access_token,
            body,
        )
    }

    fn history_preview(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/channels/{channel_id}/history/preview"),
            access_token,
            body,
        )
    }

    fn history_trim(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/channels/{channel_id}/history/trim"),
            access_token,
            body,
        )
    }

    fn history_cancel(
        &self,
        origin: &str,
        access_token: &str,
        job_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/jobs/{job_id}/cancel"),
            access_token,
            body,
        )
    }

    fn history_policy(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/channels/{channel_id}/retention/policy"),
            access_token,
            body,
        )
    }

    fn history_policy_status(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get(
            &format!("{origin}/v1/admin/channels/{channel_id}/retention/policy"),
            access_token,
        )
    }

    fn lifecycle_archive(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/channels/{channel_id}/archive"),
            access_token,
            body,
        )
    }

    fn lifecycle_restore(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/channels/{channel_id}/restore"),
            access_token,
            body,
        )
    }

    fn lifecycle_status(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get(
            &format!("{origin}/v1/admin/channels/{channel_id}/lifecycle"),
            access_token,
        )
    }

    fn lifecycle_purge(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/channels/{channel_id}/purge"),
            access_token,
            body,
        )
    }

    fn lifecycle_purge_approve(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/admin/channels/{channel_id}/purge/approve"),
            access_token,
            body,
        )
    }

    fn job_status(
        &self,
        origin: &str,
        access_token: &str,
        job_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get(&format!("{origin}/v1/admin/jobs/{job_id}"), access_token)
    }

    fn duty_create(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/duties"),
            access_token,
            body,
        )
    }

    fn transition_override(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/transitions/override"),
            access_token,
            body,
        )
    }

    fn reserve_upload(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        body: &Value,
    ) -> Result<HttpResponse, ClientError> {
        bearer_post(
            &format!("{origin}/v1/channels/{channel_id}/uploads"),
            access_token,
            body,
        )
    }

    fn upload_chunk(
        &self,
        origin: &str,
        access_token: &str,
        upload_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<HttpResponse, ClientError> {
        bearer_patch_bytes(
            &format!("{origin}/v1/uploads/{upload_id}?offset={offset}"),
            access_token,
            bytes,
        )
    }

    fn upload_status(
        &self,
        origin: &str,
        access_token: &str,
        upload_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_get(&format!("{origin}/v1/uploads/{upload_id}"), access_token)
    }

    fn complete_upload(
        &self,
        origin: &str,
        access_token: &str,
        upload_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        // Verification and rename may hash a 256 MiB file on a slow disk; the
        // server allows 600 s, so the read timeout must cover that budget
        // rather than aborting at 30 s and leaving a detached server task.
        bearer_post_with(
            &completion_agent(),
            &format!("{origin}/v1/uploads/{upload_id}/complete"),
            access_token,
            &json!({}),
            MAX_RESPONSE_BYTES,
        )
    }

    fn cancel_upload(
        &self,
        origin: &str,
        access_token: &str,
        upload_id: &str,
    ) -> Result<HttpResponse, ClientError> {
        bearer_delete(&format!("{origin}/v1/uploads/{upload_id}"), access_token)
    }

    fn download_attachment(
        &self,
        origin: &str,
        access_token: &str,
        channel_id: &str,
        message_id: &str,
        attachment_index: i64,
        range: Option<&str>,
        sink: DownloadSink<'_>,
    ) -> Result<DownloadMeta, ClientError> {
        bearer_download(
            &format!(
                "{origin}/v1/channels/{channel_id}/messages/{message_id}/attachments/{attachment_index}"
            ),
            access_token,
            range,
            sink,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Serve one JSON body to one request on a loopback port. The stub stands in
    /// for a real service so the client's response caps are exercised directly.
    fn serve_once(body: String) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub listener");
        let address = listener.local_addr().expect("stub address");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept one request");
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let count = stream.read(&mut chunk).expect("read the request");
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        (format!("http://{address}"), handle)
    }

    #[test]
    fn a_connection_is_kept_only_for_a_short_pause() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static BUILT: AtomicUsize = AtomicUsize::new(0);
        let build = || {
            BUILT.fetch_add(1, Ordering::SeqCst);
            ureq::AgentBuilder::new().build()
        };
        let kept: KeptAgent = Mutex::new(None);
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        for (after, built) in [(0, 1), (5, 1), (14, 1), (60, 2), (1, 3)] {
            // The last step is a clock that was set back.
            kept_agent(&kept, start + Duration::from_secs(after), build);
            assert_eq!(BUILT.load(Ordering::SeqCst), built, "after {after} s");
        }
    }

    #[test]
    fn accepts_a_large_catch_up_page_and_keeps_the_default_cap() {
        let page = json!({
            "events": [],
            "next_after_seq": 0,
            "head_seq": 0,
            "generation": 1,
            "visible_from_seq": 1,
            "has_more": false,
            "padding": "x".repeat(700 * 1024),
        });
        let (origin, handle) = serve_once(page.to_string());
        let response = UreqRemoteApi
            .fetch_events(&origin, "pqa_SYNTHETIC", "channel", 0)
            .expect("a catch-up page over 64 KiB is accepted");
        assert_eq!(response.status, 200);
        assert_eq!(
            response.body["padding"].as_str().expect("padding").len(),
            700 * 1024
        );
        handle.join().expect("stub thread");

        let (origin, handle) = serve_once(json!({"padding": "x".repeat(70 * 1024)}).to_string());
        let error = UreqRemoteApi
            .fetch_tombstone(&origin, "pqa_SYNTHETIC", "channel")
            .err()
            .expect("a 70 KiB tombstone response is refused");
        assert_eq!(
            error,
            ClientError::InvalidResponse,
            "every other route keeps the 64 KiB cap"
        );
        handle.join().expect("stub thread");
    }

    #[test]
    fn refuses_a_page_above_the_raised_catch_up_cap() {
        let page = json!({"padding": "x".repeat(MAX_PAGE_RESPONSE_BYTES + 1)});
        let (origin, handle) = serve_once(page.to_string());
        let error = UreqRemoteApi
            .fetch_snapshot(&origin, "pqa_SYNTHETIC", "channel", None, 0, None)
            .err()
            .expect("a page above the raised cap is refused");
        assert_eq!(error, ClientError::InvalidResponse);
        handle.join().expect("stub thread");
    }

    #[test]
    fn parses_credentials_and_redacts_debug_output() {
        let body = json!({
            "account": {
                "account_id": "a",
                "username": "synthetic-user",
                "subject": "subject-1",
            },
            "device": {"device_id": "d", "hostname_label": "synthetic-host"},
            "access_token": "pqa_SECRETACCESS",
            "access_expires_at": "2026-01-01T00:15:00Z",
            "refresh_secret": "pqr_SECRETREFRESH",
            "refresh_expires_at": "2026-01-31T00:00:00Z",
            "organisation_id": "o",
            "organisation": {"org_id": "o", "name": "Synthetic A"},
        });
        let credentials = parse_credentials(&body).expect("credentials");
        assert_eq!(credentials.organisation_id.as_deref(), Some("o"));
        assert_eq!(
            credentials.organisation_name.as_deref(),
            Some("Synthetic A")
        );
        assert_eq!(credentials.username.as_deref(), Some("synthetic-user"));
        assert_eq!(credentials.subject, "subject-1");
        assert_eq!(&*credentials.access_token, "pqa_SECRETACCESS");
        let debug = format!("{credentials:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("SECRETACCESS"));
        assert!(!debug.contains("SECRETREFRESH"));
    }

    #[test]
    fn refuses_incomplete_credential_responses() {
        for body in [
            json!({}),
            json!({"account": {}, "device": {}}),
            json!({"account": {"account_id": "a"}, "device": {"device_id": "d"}}),
        ] {
            assert_eq!(
                parse_credentials(&body).unwrap_err(),
                ClientError::InvalidResponse
            );
        }
    }

    #[test]
    fn extracts_the_server_error_code_without_echoing_the_body() {
        let body =
            json!({"error": {"code": "invalid_token", "retryable": false, "description": "x"}});
        assert_eq!(server_error_code(&body), Some("invalid_token"));
        assert_eq!(server_error_code(&json!({})), None);
    }

    fn read_request_headers(stream: &mut std::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let count = stream.read(&mut chunk).expect("read the request");
            if count == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..count]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    /// The page of a proxy says as much as an empty answer: try again.
    #[test]
    fn the_error_page_of_a_proxy_keeps_its_status() {
        let page = "<html>Synthetic</html>";
        let other = r#"{"message":"no Route matched"}"#;
        for (status, page, kept, signed_in) in [
            ("502 Bad Gateway", page, true, false),
            ("503 Service Unavailable", page, true, true),
            ("404 Not Found", page, false, false),
            // Nothing of this is a word of the server about a person.
            ("401 Unauthorized", "", false, true),
            ("403 Forbidden", "", false, true),
            ("404 Not Found", other, false, true),
            ("410 Gone", other, false, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub listener");
            let origin = format!("http://{}", listener.local_addr().expect("stub address"));
            let proxy = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept one request");
                read_request_headers(&mut stream);
                let length = page.len();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{page}"
                )
                .expect("answer");
                // Closing with a part of the request unread would take the answer back.
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let _ = std::io::copy(&mut stream, &mut std::io::sink());
            });
            let answer = if signed_in {
                bearer_get(&format!("{origin}/v1/session"), "SYNTHETIC")
            } else {
                invite_preview(&origin, "SYNTHETIC")
            };
            proxy.join().expect("proxy");
            match answer {
                Ok(answer) => assert!(kept && from_a_proxy(answer.status) && answer.body.is_null()),
                Err(error) => assert!(!kept && error == ClientError::InvalidResponse),
            }
        }
    }

    fn request_header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case(name) {
                Some(value.trim())
            } else {
                None
            }
        })
    }

    /// Serve a body that is cut mid-stream on the first request and completed
    /// from the requested offset on the second, recording both requests.
    fn serve_cut_download(
        payload: Vec<u8>,
        cut: usize,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub listener");
        let address = listener.local_addr().expect("stub address");
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let handle = std::thread::spawn(move || {
            for call in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept one request");
                let request = read_request_headers(&mut stream);
                recorded.lock().expect("request log").push(request.clone());
                let total = payload.len();
                let (start, header) = if call == 0 {
                    (
                        0,
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                             Content-Length: {total}\r\nConnection: close\r\n\r\n"
                        ),
                    )
                } else {
                    let range = request_header(&request, "range").expect("a Range request");
                    let start = range
                        .strip_prefix("bytes=")
                        .and_then(|value| value.strip_suffix('-'))
                        .and_then(|value| value.parse::<usize>().ok())
                        .expect("a byte offset");
                    (
                        start,
                        format!(
                            "HTTP/1.1 206 Partial Content\r\n\
                             Content-Type: application/octet-stream\r\n\
                             Content-Length: {}\r\nContent-Range: bytes {start}-{}/{total}\r\n\
                             Connection: close\r\n\r\n",
                            total - start,
                            total - 1,
                        ),
                    )
                };
                stream
                    .write_all(header.as_bytes())
                    .expect("write response headers");
                if call == 0 {
                    stream
                        .write_all(&payload[..cut])
                        .expect("write a partial body");
                } else {
                    stream
                        .write_all(&payload[start..])
                        .expect("write the remainder");
                }
                stream.flush().expect("flush the response");
                drop(stream);
            }
        });
        (format!("http://{address}"), requests, handle)
    }

    /// Send response headers and then stall before the body so the client's
    /// idle read timeout fires.
    fn serve_stalled_body(total: usize) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub listener");
        let address = listener.local_addr().expect("stub address");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept one request");
            let _ = read_request_headers(&mut stream);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                 Content-Length: {total}\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(header.as_bytes())
                .expect("write response headers");
            stream.flush().expect("flush the response");
            std::thread::sleep(Duration::from_millis(600));
            drop(stream);
        });
        (format!("http://{address}"), handle)
    }

    #[test]
    fn a_download_cut_mid_body_is_retryable_and_resumes_with_range() {
        use sha2::{Digest, Sha256};

        let size = (DOWNLOAD_CHUNK_BYTES * 2) + 13;
        let payload: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let cut = DOWNLOAD_CHUNK_BYTES;
        let (origin, requests, handle) = serve_cut_download(payload.clone(), cut);
        let agent = streaming_agent();
        let url = format!("{origin}/v1/channels/c/messages/m/attachments/1");
        let mut received = Vec::new();

        let first = bearer_download_with(&agent, &url, "pqa_SYNTHETIC", None, &mut |_, chunk| {
            received.extend_from_slice(chunk);
            Ok(())
        });
        assert_eq!(
            first.expect_err("a cut body is a broken link"),
            ClientError::ServiceUnavailable
        );
        assert_eq!(received.len(), cut, "the bytes already received are kept");

        let range = format!("bytes={cut}-");
        let second = bearer_download_with(
            &agent,
            &url,
            "pqa_SYNTHETIC",
            Some(&range),
            &mut |_, chunk| {
                received.extend_from_slice(chunk);
                Ok(())
            },
        )
        .expect("the resumed request completes");
        assert_eq!(second.status, 206);
        assert_eq!(received, payload);
        assert_eq!(
            format!("{:x}", Sha256::digest(&received)),
            format!("{:x}", Sha256::digest(&payload))
        );

        let recorded = requests.lock().expect("request log");
        assert_eq!(recorded.len(), 2);
        assert_eq!(request_header(&recorded[0], "range"), None);
        assert_eq!(
            request_header(&recorded[1], "range"),
            Some(format!("bytes={cut}-").as_str())
        );
        handle.join().expect("stub thread");
    }

    #[test]
    fn a_download_idle_timeout_is_retryable() {
        let (origin, handle) = serve_stalled_body(1024);
        let agent = streaming_agent_with_idle(Duration::from_millis(200));
        let url = format!("{origin}/v1/channels/c/messages/m/attachments/1");
        let mut received = Vec::new();
        let result = bearer_download_with(&agent, &url, "pqa_SYNTHETIC", None, &mut |_, chunk| {
            received.extend_from_slice(chunk);
            Ok(())
        });
        assert_eq!(
            result.expect_err("a stalled body is a broken link"),
            ClientError::ServiceUnavailable
        );
        assert!(received.is_empty());
        handle.join().expect("stub thread");
    }

    /// The most channels and sessions a server may hold are bigger than the
    /// small default limit, and must still arrive whole.
    #[test]
    fn the_largest_channel_list_and_roster_are_accepted() {
        let body = json!({"padding": "x".repeat(700 * 1024)}).to_string();
        let (origin, handle) = serve_once(body.clone());
        assert!(
            UreqRemoteApi
                .list_channels(&origin, "pqa_SYNTHETIC")
                .is_ok()
        );
        handle.join().expect("stub thread");
        let (origin, handle) = serve_once(body);
        let roster = UreqRemoteApi.channel_roster(&origin, "pqa_SYNTHETIC", "channel");
        assert!(roster.is_ok());
        handle.join().expect("stub thread");
    }

    #[test]
    fn completion_read_timeout_covers_server_600s_budget() {
        assert!(
            COMPLETION_READ_TIMEOUT >= Duration::from_secs(600),
            "complete_upload read timeout must cover the server's 600 s completion budget"
        );
    }
}
