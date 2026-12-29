//! Blocking WebSocket hint client (F-025).
//!
//! The daemon has one standard-library thread per profile and no async runtime,
//! so the client is blocking `tungstenite` over `rustls`. The socket carries
//! only content-free `{channel_id, head_seq, generation}` hints; the durable
//! events feed remains the only source of message content.
//!
//! The client sends a ping every 20 s and treats 45 s without a pong or data as
//! a dead socket. There are no server-initiated pings. Reconnects use a capped
//! exponential backoff (1 s to 300 s, ±20% jitter), honour `Retry-After` and
//! reset after a connection stays up for 60 s. Polling intervals are 30 s for
//! active channels and 120 s for idle channels, both ±20% jitter.

use super::ClientError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::{Message, WebSocketConfig};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, HandshakeError, WebSocket};

pub const PING_INTERVAL: Duration = Duration::from_secs(20);
pub const DEAD_AFTER: Duration = Duration::from_secs(45);
pub const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(300);
pub const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(60);
pub const ACTIVE_POLL: Duration = Duration::from_secs(30);
pub const IDLE_POLL: Duration = Duration::from_secs(120);
pub const MAX_FETCHES_PER_TICK: usize = 8;
/// The largest frame or message the client accepts. A `ready` frame is bounded
/// by this size rather than by a channel count, so a large account does not
/// reconnect forever.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;
/// Per-address TCP connect budget. The OS default can be minutes, which would
/// freeze the profile worker and every deferred command behind it.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Handshake read and write budget after the TCP connection is established.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The short read timeout that makes the blocking socket behave like a poll.
/// The worker waits between polls for its jobs, so a job never waits for this.
pub const POLL_TIMEOUT: Duration = Duration::from_millis(1);
/// A write budget so a stuck peer cannot pin the worker on a send.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The close code for a lapsed device grant, revoked token or organisation
/// membership: pause the profile.
pub const CLOSE_POLICY: u16 = 1008;
/// The close code for the access token's own expiry: clear the cached token,
/// refresh through the normal path and reconnect at the first backoff rung. It
/// is not a lapse and must not pause the profile.
pub const CLOSE_TOKEN_EXPIRED: u16 = 4001;

/// One content-free change hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hint {
    pub channel_id: String,
    pub head_seq: i64,
    pub generation: i64,
}

/// One channel in the server's `ready` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyChannel {
    pub channel_id: String,
    pub head_seq: i64,
}

/// The stream state reported by `sync status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    Connected,
    Reconnecting,
    Polling,
}

impl StreamState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
            Self::Polling => "polling",
        }
    }
}

/// One decoded server frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamFrame {
    Ready(Vec<ReadyChannel>),
    Hint(Hint),
}

/// How a stream failure is handled by the profile worker. An authorisation
/// failure pauses the profile and stops reconnects; a token expiry is a quiet
/// reconnect with a fresh token; a transport failure uses the capped reconnect
/// backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFailure {
    /// The credential, grant or membership lapsed: pause, do not reconnect
    /// until the profile status changes (re-login).
    Auth { code: &'static str },
    /// The access token's own expiry: clear the cached token, refresh through
    /// `open_stream` and reconnect at the first rung. Pause only if the refresh
    /// itself fails with an auth failure.
    TokenExpired,
    /// A transient transport failure: reconnect with backoff.
    Transport,
}

/// A stream failure with an optional server-requested retry delay. The
/// transport never carries a token or frame content in the error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamError {
    pub error: ClientError,
    pub retry_after: Option<u64>,
    pub failure: StreamFailure,
}

impl StreamError {
    pub fn transport(error: ClientError) -> Self {
        Self {
            error,
            retry_after: None,
            failure: StreamFailure::Transport,
        }
    }

    pub fn auth(error: ClientError, code: &'static str) -> Self {
        Self {
            error,
            retry_after: None,
            failure: StreamFailure::Auth { code },
        }
    }

    pub fn token_expired(error: ClientError) -> Self {
        Self {
            error,
            retry_after: None,
            failure: StreamFailure::TokenExpired,
        }
    }

    fn with_retry_after(mut self, retry_after: Option<u64>) -> Self {
        self.retry_after = retry_after;
        self
    }
}

/// One live socket. `poll` is non-blocking: it returns `Ok(None)` when no frame
/// arrived within the short read timeout.
pub trait StreamTransport: Send {
    fn poll(&mut self) -> Result<Option<StreamFrame>, StreamError>;
    fn ping(&mut self) -> Result<(), StreamError>;
    fn close(&mut self);
    /// The last time any frame (including a pong) was received. The worker uses
    /// this to enforce the 45 s dead-socket deadline.
    fn last_activity(&self) -> Instant;
}

/// A blocking connector. Production uses `tungstenite`; tests inject a fake.
pub trait StreamClient: Send + Sync {
    fn connect(
        &self,
        origin: &str,
        access_token: &str,
    ) -> Result<Box<dyn StreamTransport>, StreamError>;
}

/// Convert a validated service origin into the WebSocket route URL.
pub fn stream_url(origin: &str) -> Result<String, ClientError> {
    if let Some(rest) = origin.strip_prefix("https://") {
        return Ok(format!("wss://{rest}/v1/events"));
    }
    if let Some(rest) = origin.strip_prefix("http://") {
        return Ok(format!("ws://{rest}/v1/events"));
    }
    Err(ClientError::InvalidOrigin)
}

/// The production connector. The TCP connect and the TLS/WebSocket handshake
/// are bounded so a server that drops packets cannot freeze the profile worker
/// and every publish, receipt and fetch behind it.
pub struct TungsteniteStreamClient {
    connect_timeout: Duration,
    handshake_timeout: Duration,
}

impl TungsteniteStreamClient {
    pub fn new() -> Self {
        Self::with_timeouts(CONNECT_TIMEOUT, HANDSHAKE_TIMEOUT)
    }

    /// Build a connector with explicit budgets. Production uses the documented
    /// 10 s defaults; tests inject a short scale instead of an environment hook
    /// (ruling R1).
    pub fn with_timeouts(connect_timeout: Duration, handshake_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            handshake_timeout,
        }
    }
}

impl Default for TungsteniteStreamClient {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamClient for TungsteniteStreamClient {
    fn connect(
        &self,
        origin: &str,
        access_token: &str,
    ) -> Result<Box<dyn StreamTransport>, StreamError> {
        let url = stream_url(origin).map_err(StreamError::transport)?;
        let mut request = url
            .into_client_request()
            .map_err(|_| StreamError::transport(ClientError::InvalidResponse))?;
        let bearer = format!("Bearer {access_token}");
        request.headers_mut().insert(
            "authorization",
            HeaderValue::from_str(&bearer)
                .map_err(|_| StreamError::transport(ClientError::InvalidToken))?,
        );

        // Resolve once and bound each address attempt, instead of relying on
        // the OS connect timeout.
        let uri = request.uri();
        let host = uri
            .host()
            .ok_or_else(|| StreamError::transport(ClientError::InvalidOrigin))?
            .to_owned();
        let port = uri
            .port_u16()
            .unwrap_or(if uri.scheme_str() == Some("wss") {
                443
            } else {
                80
            });
        // An IPv6 address stands in brackets in a URL, and only there.
        let addresses: Vec<SocketAddr> = (host.trim_matches(['[', ']']), port)
            .to_socket_addrs()
            .map_err(|_| StreamError::transport(ClientError::ServiceUnavailable))?
            .collect();
        let mut stream = None;
        for address in addresses {
            if let Ok(connected) = TcpStream::connect_timeout(&address, self.connect_timeout) {
                stream = Some(connected);
                break;
            }
        }
        let Some(stream) = stream else {
            return Err(StreamError::transport(ClientError::ServiceUnavailable));
        };
        let _ = stream.set_read_timeout(Some(self.handshake_timeout));
        let _ = stream.set_write_timeout(Some(self.handshake_timeout));

        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        match tungstenite::client_tls_with_config(request, stream, Some(config), None) {
            Ok((socket, response)) => {
                if response.status().as_u16() != 101 {
                    return Err(StreamError::transport(ClientError::ServiceUnavailable));
                }
                Ok(Box::new(TungsteniteTransport::new(socket)))
            }
            Err(HandshakeError::Failure(WsError::Http(response))) => {
                let status = response.status().as_u16();
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok());
                let error = match status {
                    // A proxy that forbids only this connection says nothing
                    // about the sign-in, and polling goes on without it.
                    // Preserve Postquay revocation codes so retried handshakes
                    // still trigger S4-R3 draft holding and wake cancellation
                    // (SC40-003).
                    401 | 403 => match error_code(response.body().as_deref()).as_deref() {
                        None => StreamError::transport(ClientError::ServiceUnavailable),
                        Some(
                            "device_revoked" | "grant_revoked" | "refresh_reuse"
                            | "account_disabled",
                        ) => StreamError::auth(ClientError::InvalidToken, "grant_revoked"),
                        Some(_) => StreamError::auth(ClientError::InvalidToken, "invalid_token"),
                    },
                    _ => StreamError::transport(ClientError::ServiceUnavailable),
                };
                Err(error.with_retry_after(retry_after))
            }
            Err(HandshakeError::Failure(_)) | Err(HandshakeError::Interrupted(_)) => {
                Err(StreamError::transport(ClientError::ServiceUnavailable))
            }
        }
    }
}

/// Extract Postquay's `error.code` from a refused WebSocket upgrade body.
/// `None` means the refusal did not come from Postquay (for example a proxy).
fn error_code(body: Option<&[u8]>) -> Option<String> {
    body.and_then(|body| serde_json::from_slice::<Value>(body).ok())
        .and_then(|body| body["error"]["code"].as_str().map(str::to_owned))
}

struct TungsteniteTransport {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    last_activity: Instant,
}

impl TungsteniteTransport {
    fn new(mut socket: WebSocket<MaybeTlsStream<TcpStream>>) -> Self {
        // A short read timeout makes the blocking socket behave like a poll so
        // the worker can still service its job channel and keepalive timers.
        match socket.get_mut() {
            MaybeTlsStream::Plain(stream) => {
                let _ = stream.set_read_timeout(Some(POLL_TIMEOUT));
                let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
            }
            MaybeTlsStream::Rustls(stream) => {
                let _ = stream.sock.set_read_timeout(Some(POLL_TIMEOUT));
                let _ = stream.sock.set_write_timeout(Some(WRITE_TIMEOUT));
            }
            _ => {}
        }
        Self {
            socket,
            last_activity: Instant::now(),
        }
    }
}

impl StreamTransport for TungsteniteTransport {
    fn poll(&mut self) -> Result<Option<StreamFrame>, StreamError> {
        match self.socket.read() {
            Ok(Message::Text(text)) => {
                self.last_activity = Instant::now();
                parse_frame(text.as_str()).map(Some)
            }
            Ok(Message::Binary(_)) => {
                // The socket never carries bytes; a binary frame is invalid.
                Err(StreamError::transport(ClientError::InvalidResponse))
            }
            Ok(Message::Ping(payload)) => {
                self.last_activity = Instant::now();
                let _ = self.socket.send(Message::Pong(payload));
                Ok(None)
            }
            Ok(Message::Pong(_)) => {
                self.last_activity = Instant::now();
                Ok(None)
            }
            Ok(Message::Frame(_)) => {
                self.last_activity = Instant::now();
                Ok(None)
            }
            Ok(Message::Close(frame)) => {
                Err(close_failure(frame.map(|frame| u16::from(frame.code))))
            }
            Err(WsError::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                // No frame arrived; a timeout is not socket activity.
                Ok(None)
            }
            Err(_) => Err(StreamError::transport(ClientError::ServiceUnavailable)),
        }
    }

    fn ping(&mut self) -> Result<(), StreamError> {
        self.socket
            .send(Message::Ping(Default::default()))
            .map_err(|_| StreamError::transport(ClientError::ServiceUnavailable))
    }

    fn close(&mut self) {
        let _ = self.socket.close(None);
    }

    fn last_activity(&self) -> Instant {
        self.last_activity
    }
}

/// Map a server close code to the client's reconnect policy. `4001` is the
/// access token's own expiry and must be a quiet reconnect: the worker clears
/// its cached token, refreshes and reconnects. `1008` is a lapsed credential,
/// grant or membership and pauses the profile. Every other code is treated as
/// transport.
pub fn close_failure(code: Option<u16>) -> StreamError {
    match code {
        Some(CLOSE_TOKEN_EXPIRED) => StreamError::token_expired(ClientError::ServiceUnavailable),
        Some(CLOSE_POLICY) => StreamError::auth(ClientError::InvalidToken, "membership_lapsed"),
        _ => StreamError::transport(ClientError::ServiceUnavailable),
    }
}

/// Parse one text frame. Only `ready` and `hint` are accepted, and a hint is
/// rejected if it carries any field beyond the content-free contract. A `ready`
/// frame may list any number of channels: the transport bounds it by the
/// 256 KiB message limit, so a large account is not rejected and reconnected
/// forever.
pub fn parse_frame(text: &str) -> Result<StreamFrame, StreamError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| StreamError::transport(ClientError::InvalidResponse))?;
    match value.get("type").and_then(Value::as_str) {
        Some("ready") => {
            let channels = value
                .get("channels")
                .and_then(Value::as_array)
                .ok_or_else(|| StreamError::transport(ClientError::InvalidResponse))?;
            let mut ready = Vec::with_capacity(channels.len());
            for channel in channels {
                let channel_id = channel
                    .get("channel_id")
                    .and_then(Value::as_str)
                    .filter(|value| uuid::Uuid::parse_str(value).is_ok())
                    .ok_or_else(|| StreamError::transport(ClientError::InvalidResponse))?;
                let head_seq = channel
                    .get("head_seq")
                    .and_then(Value::as_i64)
                    .filter(|value| *value >= 0)
                    .ok_or_else(|| StreamError::transport(ClientError::InvalidResponse))?;
                ready.push(ReadyChannel {
                    channel_id: channel_id.to_owned(),
                    head_seq,
                });
            }
            Ok(StreamFrame::Ready(ready))
        }
        Some("hint") => {
            let allowed = ["type", "channel_id", "head_seq", "generation"];
            if value
                .as_object()
                .is_some_and(|object| object.keys().any(|key| !allowed.contains(&key.as_str())))
            {
                return Err(StreamError::transport(ClientError::InvalidResponse));
            }
            let channel_id = value
                .get("channel_id")
                .and_then(Value::as_str)
                .filter(|value| uuid::Uuid::parse_str(value).is_ok())
                .ok_or_else(|| StreamError::transport(ClientError::InvalidResponse))?;
            let head_seq = value
                .get("head_seq")
                .and_then(Value::as_i64)
                .filter(|value| *value >= 0)
                .ok_or_else(|| StreamError::transport(ClientError::InvalidResponse))?;
            let generation = value
                .get("generation")
                .and_then(Value::as_i64)
                .filter(|value| *value >= 1)
                .ok_or_else(|| StreamError::transport(ClientError::InvalidResponse))?;
            Ok(StreamFrame::Hint(Hint {
                channel_id: channel_id.to_owned(),
                head_seq,
                generation,
            }))
        }
        _ => Err(StreamError::transport(ClientError::InvalidResponse)),
    }
}

/// Capped exponential backoff with injected jitter. `jitter` is in `[0, 1)` and
/// maps to `[-20%, +20%]`, so tests never use randomness.
pub fn backoff_delay(attempt: u32, jitter: f64) -> Duration {
    let shift = attempt.min(9);
    let base_ms = (BACKOFF_INITIAL.as_millis() as u64)
        .saturating_mul(1u64 << shift)
        .min(BACKOFF_MAX.as_millis() as u64);
    let factor = 0.8 + 0.4 * jitter.clamp(0.0, 1.0);
    Duration::from_millis((base_ms as f64 * factor).round() as u64)
}

/// A server-requested retry delay. It is honoured as given, bounded by one
/// hour so a hostile header cannot pin a worker forever.
pub fn retry_after_delay(seconds: u64) -> Duration {
    Duration::from_secs(seconds.clamp(1, 3_600))
}

/// The polling interval for one channel. Active channels poll every 30 s and
/// idle channels every 120 s, both with ±20% jitter.
pub fn poll_interval(active: bool, jitter: f64) -> Duration {
    let base_ms = if active {
        ACTIVE_POLL.as_millis() as u64
    } else {
        IDLE_POLL.as_millis() as u64
    };
    let factor = 0.8 + 0.4 * jitter.clamp(0.0, 1.0);
    Duration::from_millis((base_ms as f64 * factor).round() as u64)
}

/// The reconnect state machine for one profile stream. It is process-local.
#[derive(Debug, Clone)]
pub struct StreamBackoff {
    attempt: u32,
    next_at: Instant,
    connected_at: Option<Instant>,
}

impl StreamBackoff {
    pub fn new(now: Instant) -> Self {
        Self {
            attempt: 0,
            next_at: now,
            connected_at: None,
        }
    }

    #[cfg(test)]
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn ready(&self, now: Instant) -> bool {
        now >= self.next_at
    }

    pub fn connected(&mut self, now: Instant) {
        self.next_at = now;
        self.connected_at = Some(now);
    }

    /// Reset the exponential step only after the connection stayed up for 60 s.
    pub fn note_healthy(&mut self, now: Instant) {
        if self
            .connected_at
            .is_some_and(|at| now.saturating_duration_since(at) >= BACKOFF_RESET_AFTER)
        {
            self.attempt = 0;
        }
    }

    pub fn disconnected(&mut self, now: Instant, jitter: f64) -> Duration {
        self.connected_at = None;
        let delay = backoff_delay(self.attempt, jitter);
        self.attempt = self.attempt.saturating_add(1);
        self.next_at = now + delay;
        delay
    }

    pub fn retry_after(&mut self, now: Instant, seconds: u64) -> Duration {
        self.connected_at = None;
        let delay = retry_after_delay(seconds);
        self.next_at = now + delay;
        delay
    }

    /// The access token expired. The socket must reconnect promptly with a
    /// refreshed token, so the exponential step is cleared and the next attempt
    /// is due now rather than a grown delay. This is the first rung or less.
    pub fn reconnect_now(&mut self, now: Instant) {
        self.attempt = 0;
        self.connected_at = None;
        self.next_at = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: &str = "00000000-0000-4000-8000-000000000001";

    #[test]
    fn backoff_doubles_to_the_cap_with_bounded_jitter() {
        let expected = [
            1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000, 300_000,
        ];
        for (attempt, millis) in expected.iter().enumerate() {
            for jitter in [0.0, 0.5, 0.999] {
                let delay = backoff_delay(attempt as u32, jitter).as_millis() as u64;
                let lower = (*millis as f64 * 0.8).floor() as u64;
                let upper = (*millis as f64 * 1.2).ceil() as u64;
                assert!(
                    (lower..=upper).contains(&delay),
                    "attempt {attempt} jitter {jitter}: {delay} not in {lower}..={upper}"
                );
            }
        }
        assert_eq!(backoff_delay(20, 0.5).as_secs(), 300);
    }

    #[test]
    fn retry_after_is_honoured_and_bounded() {
        assert_eq!(retry_after_delay(7), Duration::from_secs(7));
        assert_eq!(retry_after_delay(0), Duration::from_secs(1));
        assert_eq!(retry_after_delay(99_999), Duration::from_secs(3_600));
    }

    #[test]
    fn active_and_idle_poll_intervals_carry_jitter() {
        for jitter in [0.0, 0.5, 0.999] {
            let active = poll_interval(true, jitter).as_millis() as u64;
            assert!((24_000..=36_000).contains(&active), "{active}");
            let idle = poll_interval(false, jitter).as_millis() as u64;
            assert!((96_000..=144_000).contains(&idle), "{idle}");
        }
        assert_eq!(poll_interval(true, 0.5), Duration::from_secs(30));
        assert_eq!(poll_interval(false, 0.5), Duration::from_secs(120));
    }

    #[test]
    fn the_backoff_resets_only_after_a_healthy_minute() {
        let now = Instant::now();
        let mut backoff = StreamBackoff::new(now);
        assert!(backoff.ready(now));
        backoff.connected(now);
        assert_eq!(backoff.attempt(), 0);
        let delay = backoff.disconnected(now, 0.5);
        assert_eq!(delay, Duration::from_secs(1));
        assert!(!backoff.ready(now));
        assert!(backoff.ready(now + delay));

        // A quick reconnect does not reset the exponential step.
        backoff.connected(now + Duration::from_secs(10));
        let delay = backoff.disconnected(now + Duration::from_secs(20), 0.5);
        assert_eq!(delay, Duration::from_secs(2));
        assert_eq!(backoff.attempt(), 2);

        // Only a connection that stays up for 60 s resets it.
        backoff.connected(now + Duration::from_secs(30));
        backoff.note_healthy(now + Duration::from_secs(89));
        assert_eq!(backoff.attempt(), 2, "not yet a healthy minute");
        backoff.note_healthy(now + Duration::from_secs(90));
        assert_eq!(backoff.attempt(), 0);
    }

    #[test]
    fn retry_after_sets_the_next_attempt() {
        let now = Instant::now();
        let mut backoff = StreamBackoff::new(now);
        let delay = backoff.retry_after(now, 12);
        assert_eq!(delay, Duration::from_secs(12));
        assert!(!backoff.ready(now + Duration::from_secs(11)));
        assert!(backoff.ready(now + Duration::from_secs(12)));
    }

    #[test]
    fn a_token_expiry_close_reconnects_quietly_and_a_policy_close_pauses() {
        assert_eq!(CLOSE_TOKEN_EXPIRED, 4001);
        assert_eq!(CLOSE_POLICY, 1008);
        assert_eq!(
            close_failure(Some(CLOSE_TOKEN_EXPIRED)).failure,
            StreamFailure::TokenExpired
        );
        assert_eq!(
            close_failure(Some(CLOSE_POLICY)).failure,
            StreamFailure::Auth {
                code: "membership_lapsed"
            }
        );
        assert_eq!(
            close_failure(Some(1013)).failure,
            StreamFailure::Transport,
            "a lagged subscriber reconnects on the ordinary backoff"
        );
        assert_eq!(close_failure(None).failure, StreamFailure::Transport);
    }

    #[test]
    fn a_token_expiry_reconnect_resets_to_the_first_rung() {
        let now = Instant::now();
        let mut backoff = StreamBackoff::new(now);
        backoff.connected(now);
        // Grow the exponential step with two quick failures.
        backoff.disconnected(now, 0.5);
        backoff.disconnected(now, 0.5);
        assert_eq!(backoff.attempt(), 2);

        // A token expiry must not wait on the grown step: it is due immediately
        // and the next failure reports the first rung again.
        backoff.reconnect_now(now);
        assert_eq!(backoff.attempt(), 0);
        assert!(backoff.ready(now));
        let delay = backoff.disconnected(now, 0.5);
        assert_eq!(delay, Duration::from_secs(1));
    }

    #[test]
    fn parses_ready_and_content_free_hints() {
        let ready = parse_frame(&format!(
            r#"{{"type":"ready","channels":[{{"channel_id":"{CHANNEL}","head_seq":3}}]}}"#
        ))
        .expect("ready");
        assert_eq!(
            ready,
            StreamFrame::Ready(vec![ReadyChannel {
                channel_id: CHANNEL.to_owned(),
                head_seq: 3,
            }])
        );
        let hint = parse_frame(&format!(
            r#"{{"type":"hint","channel_id":"{CHANNEL}","head_seq":4,"generation":2}}"#
        ))
        .expect("hint");
        assert_eq!(
            hint,
            StreamFrame::Hint(Hint {
                channel_id: CHANNEL.to_owned(),
                head_seq: 4,
                generation: 2,
            })
        );
        assert!(
            parse_frame(&format!(
                r#"{{"type":"hint","channel_id":"{CHANNEL}","head_seq":4,"generation":2,"body":"secret"}}"#
            ))
            .is_err(),
            "a hint carrying content is refused"
        );
        assert!(
            parse_frame(r#"{"type":"hint","channel_id":"nope","head_seq":1,"generation":1}"#)
                .is_err()
        );
        assert!(parse_frame(r#"{"type":"ready","channels":[]}"#).is_ok());
        assert!(parse_frame("not json").is_err());
    }

    #[test]
    fn a_ready_frame_with_many_channels_is_accepted() {
        // 150 channels exceed the old 100-channel client cap. The transport
        // bounds the frame by 256 KiB, so the client must accept every entry
        // and schedule fetches only for its own running channels.
        let channels: Vec<String> = (1..=150)
            .map(|index| {
                format!(
                    r#"{{"channel_id":"00000000-0000-4000-8000-{:012}","head_seq":{index}}}"#,
                    index
                )
            })
            .collect();
        let frame = format!(r#"{{"type":"ready","channels":[{}]}}"#, channels.join(","));
        assert!(frame.len() < MAX_MESSAGE_BYTES);
        match parse_frame(&frame).expect("150 channels parse") {
            StreamFrame::Ready(ready) => assert_eq!(ready.len(), 150),
            other => panic!("expected ready, got {other:?}"),
        }
    }

    /// A sign-in that ends for a filter between here and the server could not be
    /// kept, although everything but this connection works.
    #[test]
    fn a_proxy_that_forbids_the_connection_ends_no_sign_in() {
        use std::io::{Read, Write};
        let disabled = r#"{"error":{"code":"account_disabled"}}"#;
        let device_revoked = r#"{"error":{"code":"device_revoked"}}"#;
        let grant_revoked = r#"{"error":{"code":"grant_revoked"}}"#;
        let refresh_reuse = r#"{"error":{"code":"refresh_reuse"}}"#;
        let invalid = r#"{"error":{"code":"invalid_token"}}"#;
        let revoked = StreamFailure::Auth {
            code: "grant_revoked",
        };
        let auth = StreamFailure::Auth {
            code: "invalid_token",
        };
        for (status, body, failure) in [
            (403, "", StreamFailure::Transport),
            (403, "<h1>Forbidden</h1>", StreamFailure::Transport),
            (403, disabled, revoked),
            (401, "", StreamFailure::Transport),
            (401, disabled, revoked),
            (401, device_revoked, revoked),
            (401, grant_revoked, revoked),
            (401, refresh_reuse, revoked),
            (401, invalid, auth),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
            let address = listener.local_addr().expect("address");
            let answered = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).expect("request");
                    request.push(byte[0]);
                }
                let head = format!("HTTP/1.1 {status} No\r\nContent-Length: {}", body.len());
                stream
                    .write_all(format!("{head}\r\n\r\n{body}").as_bytes())
                    .expect("answer");
            });
            let error = TungsteniteStreamClient::new()
                .connect(&format!("http://{address}"), "pqa_SYNTHETIC")
                .err()
                .expect("refused");
            assert_eq!(error.failure, failure, "{status} {body}");
            answered.join().expect("server");
        }
    }

    #[test]
    fn a_silent_handshake_is_bounded() {
        // A listener that accepts and never answers the handshake must not pin
        // the caller. The production budgets are 10 s; the test injects a short
        // scale so it does not wait ten seconds (no environment hook, R1).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let accepted = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept");
            std::thread::sleep(Duration::from_secs(2));
        });
        let client = TungsteniteStreamClient::with_timeouts(
            Duration::from_secs(1),
            Duration::from_millis(200),
        );
        let started = Instant::now();
        let result = client.connect(&format!("http://{address}"), "pqa_SYNTHETIC");
        assert!(result.is_err(), "a silent handshake must fail");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the handshake budget was not applied: {:?}",
            started.elapsed()
        );
        let _ = accepted.join();
    }

    #[test]
    fn converts_a_validated_origin_to_the_route_url() {
        assert_eq!(
            stream_url("https://comms.example.test").unwrap(),
            "wss://comms.example.test/v1/events"
        );
        assert_eq!(
            stream_url("http://127.0.0.1:8787").unwrap(),
            "ws://127.0.0.1:8787/v1/events"
        );
        assert_eq!(
            stream_url("ftp://x").unwrap_err(),
            ClientError::InvalidOrigin
        );
    }

    #[test]
    fn an_ipv6_address_can_be_reached() {
        // Not every machine has IPv6.
        let Ok(listener) = std::net::TcpListener::bind("[::1]:0") else {
            return;
        };
        let address = listener.local_addr().expect("address");
        let accepted = std::thread::spawn(move || listener.accept().map(|(_, peer)| peer));
        let short = Duration::from_millis(500);
        let client = TungsteniteStreamClient::with_timeouts(short, short);
        assert!(
            client
                .connect(&format!("http://{address}"), "pqa_SYNTHETIC")
                .is_err()
        );
        // Wakes the listener if nobody came.
        let waking = TcpStream::connect(address).and_then(|stream| stream.local_addr());
        let first = accepted.join().expect("listener").expect("accepted");
        assert_ne!(Some(first), waking.ok(), "no connection was made");
    }
}
