//! Content-free change hints over an authenticated WebSocket (F-025).
//!
//! `GET /v1/events` is a `Tenant` route. The bearer token is read from the
//! opening handshake headers by the existing `AuthContext` extractor; a query
//! string is never consulted. A non-upgrade request is a 400 `invalid_request`
//! before any subscription.
//!
//! The socket carries only `{channel_id, head_seq, generation}` hints. It never
//! carries a body, subject, label, token or another organisation's sequence.
//! The durable events feed remains the source of truth; a hint is a wake-up
//! signal and a dropped hint is recovered by the next poll or reconnect.
//!
//! Hints are broadcast through a bounded channel. A lagging subscriber is
//! closed rather than fed stale hints, so a slow consumer cannot grow server
//! memory or observe an obsolete sequence. An internal hint carries its
//! organisation so every socket can drop another organisation's hint before
//! any database work; the organisation is never serialized into a frame.
//!
//! Authorisation is not cached. The socket re-runs the same access-token,
//! device-grant, membership and channel checks as the Tenant extractor on
//! connect, every 30 s while idle, and on each own-organisation hint. A lapsed
//! grant, revoked token or disabled membership closes with 1008. The access
//! token's own expiry closes with 4001 even on a quiet server: that is a quiet
//! reconnect, and the client refreshes its token before reconnecting.

use crate::server::auth::tokens::{
    ACCESS_TOKEN_PREFIX, hash_secret, is_well_formed, lookup_context,
};
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::error_response;
use crate::server::sessions::parse_rfc3339_seconds;
use crate::server::{AppState, AuthRuntime};
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseCode, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use tokio::sync::{broadcast, watch};

/// The bounded hint broadcast capacity. A subscriber more than this far behind
/// is closed instead of being fed stale hints.
pub const HINT_CAPACITY: usize = 64;

/// How often an open socket re-runs the full Tenant authorisation and refreshes
/// its visible-channel set. This is the bound on how long a lapsed grant or
/// membership can keep a quiet socket open.
pub const REAUTH_INTERVAL: Duration = Duration::from_secs(30);

/// The largest number of channels sent in one `ready` frame. A larger account
/// receives several `ready` frames, so no frame can exceed the client's
/// 256 KiB message bound and force an endless reconnect loop.
pub const READY_CHUNK: usize = 100;

/// Close code for a lapsed device grant, access token or organisation
/// membership. The client pauses the profile: a refresh cannot help.
pub const CLOSE_POLICY: u16 = 1008;
/// Close code for the access token's own expiry. This is a quiet reconnect, not
/// a lapse: the client clears its cached token, refreshes and reconnects, and
/// pauses only if that refresh fails. It is deliberately distinct from 1008 so
/// a normal 15-minute token rotation never pauses a healthy profile.
pub const CLOSE_TOKEN_EXPIRED: u16 = 4001;
/// Close code for a subscriber that fell behind the bounded broadcast.
pub const CLOSE_LAGGED: u16 = 1013;
/// Close code when the server itself could not check the caller. The client
/// reconnects: nothing is known to be wrong with its sign-in.
pub const CLOSE_UNAVAILABLE: u16 = 1011;
/// The server stops or restarts; the client connects again.
pub const CLOSE_RESTART: u16 = 1012;

/// How long one frame may take to leave. A peer that stops reading would
/// otherwise hold the socket open past its own expiry and every recheck.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// One content-free change hint. It is not a durable record and never carries
/// a message body or subject. `org_id` routes the hint inside the server and is
/// never serialized into a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub channel_id: String,
    pub head_seq: i64,
    pub generation: i64,
    pub org_id: String,
    /// Somebody joined or left the channel, so each socket reads again which
    /// channels it may see. Never serialized into a frame.
    pub members_changed: bool,
}

/// One channel in a `ready` frame sent on connect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReadyChannel {
    pub channel_id: String,
    pub head_seq: i64,
}

/// The process-wide hint broadcaster. It is created once per server and shared
/// by the writer (which publishes after a commit) and every socket.
pub struct StreamHub {
    /// One queue per organisation that has a connection open, so a busy one
    /// cannot push the others behind.
    senders: Mutex<HashMap<String, broadcast::Sender<Hint>>>,
    open: Arc<Mutex<HashMap<String, usize>>>,
    stopping: watch::Sender<bool>,
}

/// The most one incoming message may hold. Clients send only control frames.
const MAX_INCOMING: usize = 4 * 1024;
/// How many live connections one account may hold at once: every computer, key
/// and browser tab of that person. Each one costs the server memory and work.
pub const MAX_STREAMS_PER_ACCOUNT: usize = 100;

/// One live connection of an account. It is counted until this is dropped.
pub struct OpenStream {
    open: Arc<Mutex<HashMap<String, usize>>>,
    account_id: String,
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = open.get_mut(&self.account_id) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.account_id);
            }
        }
    }
}

impl StreamHub {
    pub fn new() -> Self {
        Self {
            senders: Mutex::default(),
            open: Arc::default(),
            stopping: watch::Sender::new(false),
        }
    }

    /// Turns true when the server stops.
    pub fn stopping(&self) -> watch::Receiver<bool> {
        self.stopping.subscribe()
    }

    /// The server stops: every open socket says goodbye and ends.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    pub fn any_open(&self) -> bool {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        !open.is_empty()
    }

    /// Count one more live connection, or `None` when the account has too many.
    pub fn open(&self, account_id: &str) -> Option<OpenStream> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let count = open.entry(account_id.to_owned()).or_default();
        if *count >= MAX_STREAMS_PER_ACCOUNT {
            return None;
        }
        *count += 1;
        Some(OpenStream {
            open: Arc::clone(&self.open),
            account_id: account_id.to_owned(),
        })
    }

    /// The hints of one organisation from now on.
    pub fn subscribe(&self, org_id: &str) -> broadcast::Receiver<Hint> {
        let mut senders = self.senders.lock().unwrap_or_else(PoisonError::into_inner);
        senders
            .entry(org_id.to_owned())
            .or_insert_with(|| broadcast::channel(HINT_CAPACITY).0)
            .subscribe()
    }

    /// Hand a hint to the connections of its organisation, if it has any.
    fn send(&self, hint: Hint) {
        let mut senders = self.senders.lock().unwrap_or_else(PoisonError::into_inner);
        let org_id = hint.org_id.clone();
        if let Some(sender) = senders.get(&org_id)
            && sender.send(hint).is_err()
        {
            senders.remove(&org_id);
        }
    }

    /// Publish one hint after a message transaction committed. When no socket
    /// is subscribed the hint is dropped; the durable feed still advances and a
    /// client that connects later receives `ready`.
    pub fn publish_hint(&self, org_id: &str, channel_id: &str, head_seq: i64, generation: i64) {
        self.send(Hint {
            channel_id: channel_id.to_owned(),
            head_seq,
            generation,
            org_id: org_id.to_owned(),
            members_changed: false,
        });
    }

    /// Publish a hint after a channel gained or lost a member. Without it, an
    /// open socket would not know about a new channel until its next recheck,
    /// and the first messages there would arrive half a minute late.
    pub fn publish_members_changed(&self, connection: &Connection, org_id: &str, channel_id: &str) {
        let head: rusqlite::Result<(i64, i64)> = connection.query_row(
            "SELECT head_seq, generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );
        if let Ok((head_seq, generation)) = head {
            self.send(Hint {
                channel_id: channel_id.to_owned(),
                head_seq,
                generation,
                org_id: org_id.to_owned(),
                members_changed: true,
            });
        }
    }
}

impl Default for StreamHub {
    fn default() -> Self {
        Self::new()
    }
}

/// The JSON `ready` frame. It lets a reconnecting client fetch every running
/// channel immediately instead of waiting for the next hint or poll.
pub fn ready_frame(channels: &[ReadyChannel]) -> Value {
    json!({
        "type": "ready",
        "channels": channels,
    })
}

/// Split the visible channels into bounded `ready` frames. An account with no
/// channels still receives one empty `ready` frame, so the client knows the
/// socket is up and does not wait for a frame that never comes.
pub fn ready_frames(channels: &[ReadyChannel]) -> Vec<Value> {
    if channels.is_empty() {
        return vec![ready_frame(&[])];
    }
    channels.chunks(READY_CHUNK).map(ready_frame).collect()
}

/// The JSON hint frame. Content-free by construction: `org_id` is deliberately
/// omitted.
pub fn hint_frame(hint: &Hint) -> Value {
    json!({
        "type": "hint",
        "channel_id": hint.channel_id,
        "head_seq": hint.head_seq,
        "generation": hint.generation,
    })
}

/// The result of the connect-time and periodic Tenant recheck.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketState {
    /// Authorisation is current; these channels are visible to the caller.
    Active(Vec<ReadyChannel>),
    /// The access token itself expired. Close with `CLOSE_TOKEN_EXPIRED` so the
    /// client refreshes and reconnects quietly.
    TokenExpired,
    /// The token was revoked, or the device grant, organisation membership or
    /// caller identity lapsed. Close with `CLOSE_POLICY`.
    Lapsed,
}

/// The result of a per-hint membership recheck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recheck {
    /// The caller and channel are still visible; write the frame.
    Allowed,
    /// The channel is no longer visible to this caller; skip it silently.
    Skipped,
    /// The access token itself expired; close with `CLOSE_TOKEN_EXPIRED`.
    Expired,
    /// The access token was revoked or the organisation membership or device
    /// grant lapsed; close with `CLOSE_POLICY`.
    Lapsed,
}

const VISIBLE_CHANNELS_SQL: &str = "SELECT c.channel_id, c.head_seq
 FROM channel_memberships m
 CROSS JOIN channels c ON c.channel_id = m.channel_id
 WHERE m.account_id = ?2 AND m.state = 'active' AND c.org_id = ?1
 GROUP BY m.channel_id
 ORDER BY m.channel_id";

/// The caller's visible channels and their current heads. Only active channel
/// memberships in the pinned organisation are returned.
pub fn visible_channels(
    connection: &Connection,
    context: &AuthContext,
) -> Result<Vec<ReadyChannel>, AuthError> {
    let mut statement = connection
        .prepare(VISIBLE_CHANNELS_SQL)
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![context.org.org_id, context.account_id], |row| {
            Ok(ReadyChannel {
                channel_id: row.get(0)?,
                head_seq: row.get(1)?,
            })
        })
        .map_err(|_| AuthError::Internal)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Internal)
}

/// Re-run the Tenant extractor's checks for an open socket: the access token is
/// not revoked or expired, the device grant is active, the organisation
/// membership is active, and the caller is the same account, device and
/// organisation that opened the socket. An expired access token is reported
/// separately so the client can refresh quietly; every other lapse is a policy
/// close.
pub fn socket_state(
    connection: &Connection,
    token_hash: &[u8; 32],
    now: SystemTime,
    context: &AuthContext,
) -> Result<SocketState, AuthError> {
    match lookup_context(connection, token_hash, now) {
        Ok(Some(fresh)) => {
            if fresh.account_id != context.account_id
                || fresh.device_id != context.device_id
                || fresh.org.org_id != context.org.org_id
            {
                return Ok(SocketState::Lapsed);
            }
            visible_channels(connection, &fresh).map(SocketState::Active)
        }
        // A revoked token is `None`; a revoked device or grant, or disabled
        // membership is an auth error. Every one is a lapsed socket.
        Ok(None) => Ok(SocketState::Lapsed),
        Err(AuthError::TokenExpired) => Ok(SocketState::TokenExpired),
        Err(AuthError::Internal) => Err(AuthError::Internal),
        Err(_) => Ok(SocketState::Lapsed),
    }
}

/// Re-read the caller's access token, organisation membership, device grant and
/// channel membership for one hint. A revoked channel is skipped; an expired
/// access token is a quiet reconnect; a lapsed credential, grant or membership
/// closes the socket.
pub fn recheck(
    connection: &Connection,
    token_hash: &[u8; 32],
    now: SystemTime,
    context: &AuthContext,
    channel_id: &str,
) -> Result<Recheck, AuthError> {
    match lookup_context(connection, token_hash, now) {
        Ok(Some(fresh)) => {
            if fresh.account_id != context.account_id
                || fresh.device_id != context.device_id
                || fresh.org.org_id != context.org.org_id
            {
                return Ok(Recheck::Lapsed);
            }
        }
        Ok(None) => return Ok(Recheck::Lapsed),
        Err(AuthError::TokenExpired) => return Ok(Recheck::Expired),
        Err(AuthError::Internal) => return Err(AuthError::Internal),
        Err(_) => return Ok(Recheck::Lapsed),
    }
    let visible: bool = connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM channels c
                 JOIN channel_memberships m ON m.channel_id = c.channel_id
                 WHERE c.channel_id = ?1 AND c.org_id = ?2
                   AND m.account_id = ?3 AND m.state = 'active'
             )",
            params![channel_id, context.org.org_id, context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(if visible {
        Recheck::Allowed
    } else {
        Recheck::Skipped
    })
}

/// The in-memory pre-filter applied to every hint before any database work. A
/// hint for another organisation, or for a channel this socket does not
/// currently see, is dropped here. The socket refreshes its visible set every
/// `REAUTH_INTERVAL`, so a channel revoked since the last refresh is skipped at
/// the next refresh and the hint only wakes a fetch the durable feed refuses.
pub fn admits_hint(hint: &Hint, org_id: &str, visible: &HashSet<String>) -> bool {
    hint.org_id == org_id && visible.contains(&hint.channel_id)
}

/// The access token's expiry as a wall-clock instant, or `None` when the
/// server-produced timestamp cannot be parsed.
fn token_expiry(expires_at: &str) -> Option<SystemTime> {
    let seconds = parse_rfc3339_seconds(expires_at)?;
    if seconds < 0 {
        return None;
    }
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
}

/// The bearer token hash from the upgrade headers. The extractor already
/// validated the token; this repeats the same header-only read so the socket can
/// re-check that exact access-token row later. The token itself is never kept.
fn bearer_hash(headers: &HeaderMap) -> Option<[u8; 32]> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let token = value.strip_prefix("Bearer ")?.trim();
    if !is_well_formed(token, ACCESS_TOKEN_PREFIX) {
        return None;
    }
    Some(hash_secret(token))
}

/// `GET /v1/events` upgrade handler. A non-upgrade request is a 400
/// `invalid_request`; a missing or invalid token is the tenant 401 produced by
/// the extractor and middleware before this handler runs.
pub async fn events(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(ws) = ws else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            false,
            "A WebSocket upgrade is required.",
        );
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let Some(token_hash) = bearer_hash(&headers) else {
        return AuthError::InvalidToken.into_response();
    };
    let hub = state.stream();
    let Some(open) = hub.open(&context.account_id) else {
        return AuthError::TooManyAttempts.into_response();
    };
    // The body limit of the other routes does not reach an upgraded connection.
    let ws = ws
        .max_message_size(MAX_INCOMING)
        .max_frame_size(MAX_INCOMING);
    ws.on_upgrade(async move |socket| {
        handle_socket(socket, runtime, hub, context, token_hash).await;
        drop(open);
    })
}

async fn handle_socket(
    mut socket: WebSocket,
    runtime: Arc<AuthRuntime>,
    hub: Arc<StreamHub>,
    context: AuthContext,
    token_hash: [u8; 32],
) {
    // Subscribe before computing `ready`, so a hint published while the read
    // runs is queued rather than lost between the snapshot and the stream.
    let mut receiver = hub.subscribe(&context.org.org_id);
    let mut stopping = hub.stopping();

    // A socket borrows a database reader for each check and keeps none, because
    // it is idle most of the time and there may be many.
    let prepared = check(&runtime, token_hash, &context).await;
    let channels = match prepared {
        Ok(SocketState::Active(channels)) => channels,
        state => {
            let (code, reason) = close_reason(&state);
            let _ = close(&mut socket, code, reason).await;
            return;
        }
    };
    // A large account receives several bounded `ready` frames instead of one
    // frame that would exceed the client's message limit; an account with no
    // channels still receives one empty frame.
    for frame in ready_frames(&channels) {
        if send_json(&mut socket, &frame).await.is_err() {
            return;
        }
    }
    let mut visible: HashSet<String> = channels
        .iter()
        .map(|channel| channel.channel_id.clone())
        .collect();

    let Some(expires_at) = token_expiry(&context.expires_at) else {
        let _ = close(&mut socket, CLOSE_POLICY, "membership_lapsed").await;
        return;
    };
    let until_expiry = expires_at
        .duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO);
    let expiry_sleep = tokio::time::sleep(until_expiry);
    tokio::pin!(expiry_sleep);

    let mut reauth = tokio::time::interval(REAUTH_INTERVAL);
    reauth.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first interval tick is immediate; consume it so the first recheck
    // happens one interval after connect, not twice at connect.
    reauth.tick().await;

    loop {
        // A stop from before this socket subscribed is seen here.
        if *stopping.borrow_and_update() {
            let _ = close(&mut socket, CLOSE_RESTART, "server_stopping").await;
            break;
        }
        tokio::select! {
            _ = stopping.changed() => {}
            // A revoked or expired access token must not keep the socket open
            // on a quiet server, with no hint to trigger a recheck. Expiry is a
            // quiet reconnect; a revocation or lapse is a policy close.
            _ = &mut expiry_sleep => {
                let _ = close(&mut socket, CLOSE_TOKEN_EXPIRED, "token_expired").await;
                break;
            }
            _ = reauth.tick() => {
                match refresh(&mut socket, &runtime, token_hash, &context).await {
                    Some(fresh) => visible = fresh,
                    None => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(payload))) => {
                        if send(&mut socket, Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    // A client has nothing to say here.
                    Some(Ok(_)) | Some(Err(_)) => break,
                }
            }
            hint = receiver.recv() => {
                match hint {
                    Ok(hint) => {
                        if hint.members_changed && hint.org_id == context.org.org_id {
                            match refresh(&mut socket, &runtime, token_hash, &context).await {
                                Some(fresh) => visible = fresh,
                                None => break,
                            }
                        }
                        // Drop another organisation's hint and any channel this
                        // socket does not see before opening or querying a
                        // database connection.
                        if !admits_hint(&hint, &context.org.org_id, &visible) {
                            continue;
                        }
                        let checked = {
                            let context = context.clone();
                            let channel_id = hint.channel_id.clone();
                            runtime
                                .read(move |connection| {
                                    let now = SystemTime::now();
                                    recheck(connection, &token_hash, now, &context, &channel_id)
                                })
                                .await
                        };
                        let (code, reason) = match checked {
                            Ok(Recheck::Allowed) => {
                                if send_json(&mut socket, &hint_frame(&hint)).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            Ok(Recheck::Skipped) => continue,
                            Ok(Recheck::Expired) => (CLOSE_TOKEN_EXPIRED, "token_expired"),
                            Ok(Recheck::Lapsed) => (CLOSE_POLICY, "membership_lapsed"),
                            Err(_) => (CLOSE_UNAVAILABLE, "stream_unavailable"),
                        };
                        let _ = close(&mut socket, code, reason).await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // The subscriber fell behind the bounded broadcast. The
                        // durable feed is authoritative; close so the client
                        // reconnects and fetches from its cursor.
                        let _ = close(&mut socket, CLOSE_LAGGED, "lagged").await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Why a socket that may not go on is closed. Only a real loss of access tells
/// the computer to stop; a fault of the server's own lets it reconnect.
fn close_reason(state: &Result<SocketState, AuthError>) -> (u16, &'static str) {
    match state {
        Ok(SocketState::TokenExpired) => (CLOSE_TOKEN_EXPIRED, "token_expired"),
        Ok(SocketState::Lapsed) => (CLOSE_POLICY, "membership_lapsed"),
        Ok(SocketState::Active(_)) | Err(_) => (CLOSE_UNAVAILABLE, "stream_unavailable"),
    }
}

async fn check(
    runtime: &AuthRuntime,
    token_hash: [u8; 32],
    context: &AuthContext,
) -> Result<SocketState, AuthError> {
    let context = context.clone();
    runtime
        .read(move |connection| socket_state(connection, &token_hash, SystemTime::now(), &context))
        .await
}

/// Check the socket's authorisation again and read which channels it may see
/// now. `None` means the socket has been closed.
async fn refresh(
    socket: &mut WebSocket,
    runtime: &AuthRuntime,
    token_hash: [u8; 32],
    context: &AuthContext,
) -> Option<HashSet<String>> {
    let state = check(runtime, token_hash, context).await;
    if let Ok(SocketState::Active(channels)) = state {
        let visible = channels.into_iter().map(|channel| channel.channel_id);
        return Some(visible.collect());
    }
    let (code, reason) = close_reason(&state);
    let _ = close(socket, code, reason).await;
    None
}

async fn send_json(socket: &mut WebSocket, value: &Value) -> Result<(), ()> {
    send(socket, Message::Text(value.to_string().into())).await
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) -> Result<(), ()> {
    let frame = CloseFrame {
        code: CloseCode::from(code),
        reason: reason.into(),
    };
    send(socket, Message::Close(Some(frame))).await
}

/// Send one frame, or fail once `SEND_TIMEOUT` has passed. The caller drops the
/// socket on failure.
async fn send<S>(socket: &mut S, message: Message) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    send_within(socket, message, SEND_TIMEOUT).await
}

async fn send_within<S>(socket: &mut S, message: Message, limit: Duration) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    match tokio::time::timeout(limit, futures_util::SinkExt::send(socket, message)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::test_support::migrated_connection;
    use uuid::Uuid;

    const TOKEN_HASH: [u8; 32] = [7u8; 32];

    struct Fixture {
        context: AuthContext,
        channel_id: String,
        agent_id: String,
        token_hash: [u8; 32],
    }

    fn fixture(connection: &Connection) -> Fixture {
        let org_id = Uuid::new_v4().to_string();
        let account_id = Uuid::new_v4().to_string();
        let device_id = Uuid::new_v4().to_string();
        let grant_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, 'Synthetic', '2026-01-01T00:00:00Z')",
                params![org_id],
            )
            .expect("organisation");
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'subject-1',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account_id],
            )
            .expect("account");
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, 'host', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![device_id, account_id],
            )
            .expect("device");
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'member', 'human', 'active',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account_id],
            )
            .expect("org membership");
        connection
            .execute(
                "INSERT INTO device_org_grants
                 (grant_id, device_id, org_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', '2026-01-01T00:00:00Z')",
                params![grant_id, device_id, org_id, account_id],
            )
            .expect("grant");
        connection
            .execute(
                "INSERT INTO access_tokens
                 (token_hash, account_id, device_id, grant_id, org_id, issued_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, '2026-01-01T00:00:00Z', '2030-01-01T00:00:00Z')",
                params![
                    TOKEN_HASH.as_slice(),
                    account_id,
                    device_id,
                    grant_id,
                    org_id
                ],
            )
            .expect("access token");
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, created_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                params![channel_id, org_id],
            )
            .expect("channel");
        let agent_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent_id, channel_id, account_id],
            )
            .expect("agent");
        connection
            .execute(
                "INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq,
                  state, joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'member', 1, 'active', '2026-01-01T00:00:00Z')",
                params![channel_id, agent_id, account_id, device_id],
            )
            .expect("channel membership");
        let context = AuthContext {
            account_id,
            device_id,
            credential_id: grant_id,
            token_hash: None,
            expires_at: "2030-01-01T00:00:00Z".to_owned(),
            org: OrgContext {
                org_id,
                name: "Synthetic".to_owned(),
                role: OrgRole::Member,
                kind: OrgKind::Human,
            },
        };
        Fixture {
            context,
            channel_id,
            agent_id,
            token_hash: TOKEN_HASH,
        }
    }

    fn now() -> SystemTime {
        let seconds = parse_rfc3339_seconds("2026-06-01T00:00:00Z").expect("now");
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64)
    }

    #[test]
    fn a_hint_is_content_free() {
        let hint = Hint {
            channel_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            head_seq: 7,
            generation: 2,
            org_id: "00000000-0000-4000-8000-0000000000ff".to_owned(),
            members_changed: false,
        };
        let frame = hint_frame(&hint);
        let object = frame.as_object().expect("object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["channel_id", "generation", "head_seq", "type"]);
        let text = frame.to_string();
        for forbidden in ["body", "subject", "token", "agent", "account", "org"] {
            assert!(!text.contains(forbidden), "hint leaked {forbidden}");
        }
    }

    #[test]
    fn a_lagging_subscriber_is_lagged_not_buffered() {
        let hub = StreamHub::new();
        let mut receiver = hub.subscribe("org");
        let mut other = hub.subscribe("other");
        for seq in 1..=(HINT_CAPACITY as i64 + 2) {
            hub.publish_hint("org", "channel", seq, 1);
        }
        match receiver.try_recv() {
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                assert!(skipped >= 1, "the oldest hints were dropped");
            }
            other => panic!("expected Lagged, got {other:?}"),
        }
        // Another organisation is not pushed behind by it, and hears its own.
        assert_eq!(other.try_recv(), Err(broadcast::error::TryRecvError::Empty));
        hub.publish_hint("other", "channel", 1, 1);
        assert_eq!(other.try_recv().expect("its own").org_id, "other");
        // An organisation nobody listens to any more is forgotten.
        drop(other);
        hub.publish_hint("other", "channel", 2, 1);
        assert_eq!(hub.senders.lock().expect("senders").len(), 1);
    }

    #[test]
    fn ready_lists_only_visible_channels_in_the_pinned_organisation() {
        let connection = migrated_connection();
        let fixture = fixture(&connection);
        let ready = visible_channels(&connection, &fixture.context).expect("ready");
        assert_eq!(
            ready,
            vec![ReadyChannel {
                channel_id: fixture.channel_id.clone(),
                head_seq: 0,
            }]
        );

        // Another organisation's channel is never listed.
        let other_org = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, 'Other', '2026-01-01T00:00:00Z')",
                params![other_org],
            )
            .expect("other organisation");
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, created_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                params![Uuid::new_v4().to_string(), other_org],
            )
            .expect("other channel");
        let ready = visible_channels(&connection, &fixture.context).expect("ready");
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].channel_id, fixture.channel_id);
    }

    #[test]
    fn a_revoked_channel_is_skipped_and_a_lapsed_grant_closes() {
        let connection = migrated_connection();
        let fixture = fixture(&connection);
        assert_eq!(
            recheck(
                &connection,
                &fixture.token_hash,
                now(),
                &fixture.context,
                &fixture.channel_id
            )
            .expect("recheck"),
            Recheck::Allowed
        );

        connection
            .execute(
                "UPDATE channel_memberships SET state = 'revoked'
                 WHERE channel_id = ?1 AND account_id = ?2",
                params![fixture.channel_id, fixture.context.account_id],
            )
            .expect("revoke membership");
        assert_eq!(
            recheck(
                &connection,
                &fixture.token_hash,
                now(),
                &fixture.context,
                &fixture.channel_id
            )
            .expect("recheck"),
            Recheck::Skipped,
            "a revoked channel is skipped, not closed"
        );

        connection
            .execute(
                "UPDATE device_org_grants SET state = 'revoked'
                 WHERE org_id = ?1 AND device_id = ?2 AND account_id = ?3",
                params![
                    fixture.context.org.org_id,
                    fixture.context.device_id,
                    fixture.context.account_id
                ],
            )
            .expect("revoke grant");
        assert_eq!(
            recheck(
                &connection,
                &fixture.token_hash,
                now(),
                &fixture.context,
                &fixture.channel_id
            )
            .expect("recheck"),
            Recheck::Lapsed,
            "a lapsed device grant closes the socket"
        );
    }

    #[test]
    fn a_channel_in_another_organisation_is_skipped() {
        let connection = migrated_connection();
        let fixture = fixture(&connection);
        assert_eq!(
            recheck(
                &connection,
                &fixture.token_hash,
                now(),
                &fixture.context,
                &Uuid::new_v4().to_string()
            )
            .expect("recheck"),
            Recheck::Skipped
        );
    }

    #[test]
    fn an_expired_token_is_a_quiet_reconnect_and_a_revoked_one_lapses() {
        assert_eq!(CLOSE_TOKEN_EXPIRED, 4001);
        assert_eq!(CLOSE_POLICY, 1008);
        let connection = migrated_connection();
        let fixture = fixture(&connection);
        assert!(
            matches!(
                socket_state(&connection, &fixture.token_hash, now(), &fixture.context)
                    .expect("state"),
                SocketState::Active(_)
            ),
            "an active token is accepted"
        );

        // An expired access token is reported separately from a lapse, so the
        // client can refresh and reconnect quietly instead of pausing.
        connection
            .execute(
                "UPDATE access_tokens SET expires_at = '2026-01-01T00:00:00Z'
                 WHERE token_hash = ?1",
                params![fixture.token_hash.as_slice()],
            )
            .expect("expire token");
        assert_eq!(
            socket_state(&connection, &fixture.token_hash, now(), &fixture.context).expect("state"),
            SocketState::TokenExpired,
            "an expired token is a 4001 quiet reconnect, not a lapse"
        );
        assert_eq!(
            recheck(
                &connection,
                &fixture.token_hash,
                now(),
                &fixture.context,
                &fixture.channel_id
            )
            .expect("recheck"),
            Recheck::Expired
        );

        // A revoked access token is a policy close, even with a valid grant.
        connection
            .execute(
                "UPDATE access_tokens SET expires_at = '2030-01-01T00:00:00Z',
                        revoked_at = '2026-05-01T00:00:00Z'
                 WHERE token_hash = ?1",
                params![fixture.token_hash.as_slice()],
            )
            .expect("revoke token");
        assert_eq!(
            socket_state(&connection, &fixture.token_hash, now(), &fixture.context).expect("state"),
            SocketState::Lapsed,
            "a revoked access token still closes with 1008"
        );
        assert_eq!(
            recheck(
                &connection,
                &fixture.token_hash,
                now(),
                &fixture.context,
                &fixture.channel_id
            )
            .expect("recheck"),
            Recheck::Lapsed
        );
    }

    #[test]
    fn a_lapsed_membership_or_device_lapses_the_socket() {
        let connection = migrated_connection();
        let first = fixture(&connection);
        connection
            .execute(
                "UPDATE org_memberships SET state = 'disabled'
                 WHERE org_id = ?1 AND account_id = ?2",
                params![first.context.org.org_id, first.context.account_id],
            )
            .expect("disable membership");
        assert_eq!(
            socket_state(&connection, &first.token_hash, now(), &first.context).expect("state"),
            SocketState::Lapsed
        );

        let connection = migrated_connection();
        let second = fixture(&connection);
        connection
            .execute(
                "UPDATE devices SET revoked_at = '2026-05-01T00:00:00Z' WHERE device_id = ?1",
                params![second.context.device_id],
            )
            .expect("revoke device");
        assert_eq!(
            socket_state(&connection, &second.token_hash, now(), &second.context).expect("state"),
            SocketState::Lapsed
        );
    }

    #[test]
    fn a_foreign_hint_is_dropped_before_any_database_work() {
        // The socket runs a database recheck only for an own-organisation hint
        // for a channel in its visible set. The counter stands in for that
        // database work.
        let visible: HashSet<String> = ["channel-own".to_owned()].into_iter().collect();
        let hints = [
            Hint {
                channel_id: "channel-own".to_owned(),
                head_seq: 3,
                generation: 1,
                org_id: "org-b".to_owned(),
                members_changed: false,
            },
            Hint {
                channel_id: "channel-other".to_owned(),
                head_seq: 3,
                generation: 1,
                org_id: "org-a".to_owned(),
                members_changed: false,
            },
            Hint {
                channel_id: "channel-own".to_owned(),
                head_seq: 3,
                generation: 1,
                org_id: "org-a".to_owned(),
                members_changed: false,
            },
        ];
        let mut db_checks = 0;
        for hint in &hints {
            if admits_hint(hint, "org-a", &visible) {
                db_checks += 1;
            }
        }
        assert_eq!(
            db_checks, 1,
            "only the own-organisation visible hint checks"
        );
    }

    #[test]
    fn ready_is_chunked_for_a_large_account() {
        let connection = migrated_connection();
        let fixture = fixture(&connection);
        // 149 more channels: a large account exceeds one 100-channel frame.
        for _ in 1..150 {
            let channel_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO channels (channel_id, org_id, created_at)
                     VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                    params![channel_id, fixture.context.org.org_id],
                )
                .expect("channel");
            let agent_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO channel_agents
                     (agent_id, channel_id, account_id, state, created_at)
                     VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                    params![agent_id, channel_id, fixture.context.account_id],
                )
                .expect("agent");
            connection
                .execute(
                    "INSERT INTO channel_memberships
                     (channel_id, agent_id, account_id, device_id, role, visible_from_seq,
                      state, joined_at)
                     VALUES (?1, ?2, ?3, ?4, 'member', 1, 'active',
                             '2026-01-01T00:00:00Z')",
                    params![
                        channel_id,
                        agent_id,
                        fixture.context.account_id,
                        fixture.context.device_id
                    ],
                )
                .expect("channel membership");
        }
        let ready = visible_channels(&connection, &fixture.context).expect("ready");
        assert_eq!(ready.len(), 150);
        let frames = ready_frames(&ready);
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[0]["channels"].as_array().expect("channels").len(),
            READY_CHUNK
        );
        assert_eq!(
            frames[1]["channels"].as_array().expect("channels").len(),
            50
        );
        // Each frame stays well inside the client's 256 KiB message bound.
        for frame in &frames {
            assert!(frame.to_string().len() < 256 * 1024);
        }
        assert_eq!(fixture.agent_id.len(), 36);
    }

    #[test]
    fn an_account_with_no_channels_still_receives_one_ready_frame() {
        let frames = ready_frames(&[]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"].as_str(), Some("ready"));
        assert_eq!(frames[0]["channels"].as_array().expect("channels").len(), 0);
    }

    #[tokio::test]
    async fn a_peer_that_stops_reading_cannot_hold_a_send_open() {
        struct Stuck;
        impl futures_util::Sink<Message> for Stuck {
            type Error = ();
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Pending
            }
            fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), ()> {
                Ok(())
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Pending
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Pending
            }
        }
        let limit = Duration::from_millis(20);
        let mut stuck = Stuck;
        let sent = tokio::time::timeout(
            Duration::from_secs(5),
            send_within(&mut stuck, Message::Text("x".into()), limit),
        );
        assert_eq!(sent.await, Ok(Err(())));
    }

    #[test]
    fn a_fault_of_the_servers_own_never_asks_for_a_new_sign_in() {
        use crate::client::ws::{StreamFailure, close_failure};
        let failure = |state| close_failure(Some(close_reason(&state).0)).failure;
        assert_eq!(failure(Err(AuthError::Internal)), StreamFailure::Transport);
        let lapsed = failure(Ok(SocketState::Lapsed));
        assert!(matches!(lapsed, StreamFailure::Auth { .. }));
        let expired = failure(Ok(SocketState::TokenExpired));
        assert_eq!(expired, StreamFailure::TokenExpired);
    }

    #[test]
    fn one_account_cannot_hold_every_connection() {
        let hub = StreamHub::new();
        let mut open: Vec<_> = (0..MAX_STREAMS_PER_ACCOUNT)
            .map(|_| hub.open("maya").expect("within the limit"))
            .collect();
        assert!(hub.open("maya").is_none());
        assert!(hub.open("sam").is_some(), "others are not affected");
        open.pop();
        assert!(hub.open("maya").is_some(), "a closed one makes room");
    }

    #[test]
    fn cycle48_visible_channels_uses_active_by_account_index() {
        let mut connection = Connection::open_in_memory().expect("db");
        crate::server::migrate::run(&mut connection).expect("migrate");
        let mut stmt = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {VISIBLE_CHANNELS_SQL}"))
            .expect("prepare");
        let plan = stmt
            .query_map(params!["org-1", "acc-1"], |row| row.get::<_, String>(3))
            .expect("plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("channel_memberships_active_by_account")
                && !plan.contains("SCAN c")
                && !plan.contains("SCAN m"),
            "VISIBLE_CHANNELS_SQL must drive via channel_memberships_active_by_account:\n{plan}"
        );
    }
}
