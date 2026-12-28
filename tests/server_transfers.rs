//! F-036 atomic transfer commit integration tests.
//!
//! Synthetic accounts, devices, one-use invites and a disposable
//! temporary database only. No real identity provider, channel, message or
//! credential is contacted. The real `postquay serve` binary is used, and the
//! lost-response case goes through the test-only TCP proxy.

mod support;

use serde_json::{Value, json};
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;
use support::proxy::DroppingProxy;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, invite, post, private_tempdir, wait_until_ready,
};
use tungstenite::WebSocket;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::Message;
use tungstenite::stream::MaybeTlsStream;

const ORG: &str = "77777777-7777-4777-8777-777777777777";

fn start() -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [OrganisationSeed {
        id: ORG,
        name: "Synthetic",
        admin: "subject-a",
    }];
    std::fs::write(
        &config,
        config_text(directory.path(), "127.0.0.1:0", &seeds),
    )
    .expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange(server: &TestServer, subject: &str, hostname: &str) -> Value {
    let body = json!({
        "invite": invite(server.address, subject, ORG),"device": {"hostname_label": hostname, "platform": "linux"},
    });
    let (status, value) = post(server.address, "/v1/auth/exchange", &body, None);
    assert_eq!(status, 200, "exchange failed: {value}");
    value
}

fn access(value: &Value) -> String {
    value["access_token"]
        .as_str()
        .expect("access token")
        .to_owned()
}

fn account(value: &Value) -> String {
    value["account"]["account_id"]
        .as_str()
        .expect("account id")
        .to_owned()
}

fn add_member(server: &TestServer, admin_token: &str, subject: &str) {
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({"role": "member", "kind": "human", "name": subject}),
        Some(admin_token),
    );
    assert_eq!(status, 201, "add member failed: {body}");
}

fn create_channel(server: &TestServer, token: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/channels",
        &json!({"name": "pilot", "agent": "infra"}),
        Some(token),
    );
    assert_eq!(status, 201, "channel creation failed: {body}");
    body
}

#[allow(clippy::too_many_arguments)]
fn join(
    server: &TestServer,
    admin_token: &str,
    channel_id: &str,
    subject: &str,
    agent_name: &str,
    hostname: &str,
) -> (String, String, String) {
    add_member(server, admin_token, subject);
    let value = exchange(server, subject, hostname);
    let token = access(&value);
    let account_id = account(&value);
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({"intended_account_id": account_id, "agent_name": agent_name}),
        Some(admin_token),
    );
    assert_eq!(status, 201, "{invitation}");
    let invite = invitation["invite"].as_str().expect("invite");
    let rest = invite.strip_prefix("postquay://").expect("invite scheme");
    let (_origin, rest) = rest.split_once("/join/").expect("join path");
    let (invite_id, secret) = rest.split_once('#').expect("invite id and secret");
    let (status, redeemed) = post(
        server.address,
        "/v1/invitations/redeem",
        &json!({"invite_id": invite_id, "secret": secret}),
        Some(&token),
    );
    assert_eq!(status, 200, "{redeemed}");
    let agent_id = redeemed["agent_id"].as_str().expect("agent").to_owned();
    (token, account_id, agent_id)
}

fn create_session(server: &TestServer, token: &str, channel_id: &str, agent_id: &str) -> String {
    let (status, body) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
        Some(token),
    );
    assert_eq!(status, 201, "session creation failed: {body}");
    body["session_id"].as_str().expect("session id").to_owned()
}

fn publish(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        body,
        Some(token),
    )
}

fn question(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    recipient: &str,
) -> String {
    let message_id = uuid::Uuid::new_v4().to_string();
    let (status, body) = publish(
        server,
        token,
        channel_id,
        &json!({
            "message_id": message_id,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session_id,
            "kind": "question",
            "recipient": recipient,
            "subject": "deploy",
            "body": "Can you deploy the pilot?",
        }),
    );
    assert_eq!(status, 201, "{body}");
    message_id
}

fn status_message(server: &TestServer, token: &str, channel_id: &str, session_id: &str) -> String {
    let message_id = uuid::Uuid::new_v4().to_string();
    let (status, body) = publish(
        server,
        token,
        channel_id,
        &json!({
            "message_id": message_id,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session_id,
            "kind": "status",
            "subject": "checkpoint",
            "body": "Objective, checks and next safe step.",
        }),
    );
    assert_eq!(status, 201, "{body}");
    message_id
}

fn reply(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    parent: &str,
    kind: &str,
) -> (u16, Value) {
    publish(
        server,
        token,
        channel_id,
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session_id,
            "kind": kind,
            "reply_to": parent,
            "body": "Successor reply.",
        }),
    )
}

fn preview(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions/preview"),
        body,
        Some(token),
    )
}

fn apply_at(address: SocketAddr, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        address,
        &format!("/v1/channels/{channel_id}/transitions"),
        body,
        Some(token),
    )
}

fn apply(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    apply_at(server.address, token, channel_id, body)
}

/// Post one accept through a proxy that drops the response after the server
/// committed. Returns true when the response was lost on the wire.
fn apply_dropped(address: SocketAddr, token: &str, channel_id: &str, body: &Value) -> bool {
    let url = format!("http://{address}/v1/channels/{channel_id}/transitions");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build();
    match agent
        .post(&url)
        .set("authorization", &format!("Bearer {token}"))
        .send_json(body.clone())
    {
        Ok(_) => false,
        Err(ureq::Error::Status(_, _)) => false,
        Err(_) => true,
    }
}

fn create_duty(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    name: &str,
    holder: &str,
) -> Value {
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/duties"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "name": name,
            "holder_agent_id": holder,
        }),
        Some(token),
    );
    assert_eq!(status, 201, "{body}");
    body
}

fn coordination(server: &TestServer, token: &str, channel_id: &str) -> Value {
    let (status, view) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/coordination"),
        Some(token),
    );
    assert_eq!(status, 200, "{view}");
    view
}

fn grant_role(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    target_agent_id: &str,
    revision: i64,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/coordination/grant"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "target_agent_id": target_agent_id,
            "revision": revision,
        }),
        Some(token),
    )
}

fn acquire_role_lease(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    holder_agent_id: &str,
    revision: i64,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/coordination/lease"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "holder_agent_id": holder_agent_id,
            "revision": revision,
        }),
        Some(token),
    )
}

fn claim(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    message_id: &str,
    session_id: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages/{message_id}/claim"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "generation": 1,
        }),
        Some(token),
    )
}

fn release_claim(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    lease_id: &str,
    session_id: &str,
    fencing: i64,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/leases/{lease_id}/release"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "fencing": fencing,
        }),
        Some(token),
    )
}

#[allow(clippy::too_many_arguments)]
fn record_effect(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    lease_id: &str,
    session_id: &str,
    fencing: i64,
    effect_id: &str,
    phase: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/leases/{lease_id}/effects"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "fencing": fencing,
            "effect_id": effect_id,
            "effect_ref": "job-7361",
            "phase": phase,
        }),
        Some(token),
    )
}

fn resolve_effect(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    effect_id: &str,
    resolution: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/effects/{effect_id}/resolve"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "resolution": resolution,
        }),
        Some(token),
    )
}

fn effect_row(server: &TestServer, channel_id: &str, effect_id: &str) -> (String, Option<String>) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT phase, resolution FROM claim_effects
             WHERE channel_id = ?1 AND effect_id = ?2",
            rusqlite::params![channel_id, effect_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("effect row")
}

fn claim_states(server: &TestServer, channel_id: &str, message_id: &str) -> Vec<String> {
    claims_for(server, channel_id, message_id)
        .into_iter()
        .map(|row| row.0)
        .collect()
}

fn event_count(server: &TestServer, kind: &str, channel_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT count(*) FROM events WHERE channel_id = ?1 AND kind = ?2",
            rusqlite::params![channel_id, kind],
            |row| row.get(0),
        )
        .expect("event count")
}

fn notice_count(server: &TestServer, channel_id: &str, notice: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT count(*) FROM notice_receipts WHERE channel_id = ?1 AND notice = ?2",
            rusqlite::params![channel_id, notice],
            |row| row.get(0),
        )
        .expect("notice count")
}

fn count(server: &TestServer, table: &str, channel_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            &format!("SELECT count(*) FROM {table} WHERE channel_id = ?1"),
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("count")
}

fn work_row(server: &TestServer, channel_id: &str, work_id: &str) -> (Option<String>, i64) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT holder_agent_id, revision FROM work_assignments
             WHERE channel_id = ?1 AND work_id = ?2",
            rusqlite::params![channel_id, work_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("work row")
}

fn duty_row(server: &TestServer, channel_id: &str, duty_id: &str) -> (Option<String>, i64) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT holder_agent_id, revision FROM named_duties
             WHERE channel_id = ?1 AND duty_id = ?2",
            rusqlite::params![channel_id, duty_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("duty row")
}

fn coordinator_row(server: &TestServer, channel_id: &str) -> (Option<String>, i64, i64) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT holder_agent_id, revision, lease_fencing FROM channel_coordinators
             WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("coordinator row")
}

fn approval_count(server: &TestServer, channel_id: &str, proposal_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT count(*) FROM proposal_approvals
             WHERE channel_id = ?1 AND proposal_id = ?2",
            rusqlite::params![channel_id, proposal_id],
            |row| row.get(0),
        )
        .expect("approval count")
}

fn proposal_state(server: &TestServer, channel_id: &str, proposal_id: &str) -> String {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT state FROM transfer_proposals WHERE channel_id = ?1 AND proposal_id = ?2",
            rusqlite::params![channel_id, proposal_id],
            |row| row.get(0),
        )
        .expect("proposal state")
}

fn role_leases(server: &TestServer, channel_id: &str) -> Vec<(String, String, String, i64)> {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let mut statement = connection
        .prepare(
            "SELECT lease_id, holder_agent_id, state, fencing FROM coordinator_leases
             WHERE channel_id = ?1 ORDER BY granted_at, lease_id",
        )
        .expect("prepare");
    statement
        .query_map(rusqlite::params![channel_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn claims_for(
    server: &TestServer,
    channel_id: &str,
    message_id: &str,
) -> Vec<(String, Option<String>)> {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let mut statement = connection
        .prepare(
            "SELECT state, released_at FROM claims
             WHERE channel_id = ?1 AND message_id = ?2 ORDER BY granted_at, lease_id",
        )
        .expect("prepare");
    statement
        .query_map(rusqlite::params![channel_id, message_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn head(server: &TestServer, channel_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("head")
}

fn generation(server: &TestServer, channel_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("generation")
}

/// A stable dump of every column of every row in one table, used to prove a
/// transfer never touches authorship, sessions or credential rows.
fn dump(server: &TestServer, table: &str) -> String {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let mut statement = connection
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .expect("prepare");
    let columns = statement.column_count();
    let mut rows = statement.query([]).expect("query");
    let mut out = String::new();
    while let Some(row) = rows.next().expect("row") {
        for index in 0..columns {
            match row.get_ref(index).expect("column") {
                rusqlite::types::ValueRef::Null => out.push_str("<null>"),
                rusqlite::types::ValueRef::Integer(value) => out.push_str(&value.to_string()),
                rusqlite::types::ValueRef::Real(value) => out.push_str(&value.to_string()),
                rusqlite::types::ValueRef::Text(value) => {
                    out.push_str(&String::from_utf8_lossy(value))
                }
                rusqlite::types::ValueRef::Blob(value) => {
                    out.push_str(&format!("blob:{}", value.len()))
                }
            }
            out.push('|');
        }
        out.push('\n');
    }
    out
}

fn message_row(server: &TestServer, channel_id: &str, message_id: &str) -> String {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let mut statement = connection
        .prepare(
            "SELECT sender_agent_id, recipient_agent_id, kind, subject, body, created_at
             FROM messages WHERE channel_id = ?1 AND message_id = ?2",
        )
        .expect("prepare");
    let mut rows = statement
        .query(rusqlite::params![channel_id, message_id])
        .expect("query");
    let mut out = String::new();
    while let Some(row) = rows.next().expect("row") {
        for index in 0..6 {
            match row.get_ref(index).expect("column") {
                rusqlite::types::ValueRef::Null => out.push_str("<null>"),
                rusqlite::types::ValueRef::Text(value) => {
                    out.push_str(&String::from_utf8_lossy(value))
                }
                other => out.push_str(&format!("{other:?}")),
            }
            out.push('|');
        }
    }
    out.push_str(&message_attribution(server, channel_id, message_id));
    out
}

/// The immutable attribution snapshot the `message_published` event stored for
/// one message, which a transfer must never rewrite.
fn message_attribution(server: &TestServer, channel_id: &str, message_id: &str) -> String {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let mut statement = connection
        .prepare(
            "SELECT actor_account_id, actor_username, actor_hostname, actor_agent_name
             FROM events
             WHERE channel_id = ?1 AND kind = 'message_published'
               AND payload LIKE '%\"message_id\":\"' || ?2 || '\"%'",
        )
        .expect("prepare");
    let mut rows = statement
        .query(rusqlite::params![channel_id, message_id])
        .expect("query");
    let mut out = String::new();
    while let Some(row) = rows.next().expect("row") {
        for index in 0..4 {
            match row.get_ref(index).expect("column") {
                rusqlite::types::ValueRef::Null => out.push_str("<null>"),
                rusqlite::types::ValueRef::Text(value) => {
                    out.push_str(&String::from_utf8_lossy(value))
                }
                other => out.push_str(&format!("{other:?}")),
            }
            out.push('|');
        }
    }
    out
}

fn payloads(server: &TestServer, channel_id: &str) -> Vec<String> {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let mut out = Vec::new();
    {
        let mut statement = connection
            .prepare(
                "SELECT payload FROM events
                 WHERE channel_id = ?1 AND kind IN ('work_transferred','coordinator_changed')",
            )
            .expect("prepare");
        let rows = statement
            .query_map(rusqlite::params![channel_id], |row| row.get::<_, String>(0))
            .expect("query");
        for row in rows {
            out.push(row.expect("payload"));
        }
    }
    {
        let mut statement = connection
            .prepare(
                "SELECT result_json FROM mutation_receipts
                 WHERE channel_id = ?1 AND kind = 'transfer'",
            )
            .expect("prepare");
        let rows = statement
            .query_map(rusqlite::params![channel_id], |row| row.get::<_, String>(0))
            .expect("query");
        for row in rows {
            out.push(row.expect("result"));
        }
    }
    out
}

fn connect(server: &TestServer, token: &str) -> WebSocket<MaybeTlsStream<TcpStream>> {
    let url = format!("ws://{}/v1/events", server.address);
    let mut request = url.into_client_request().expect("client request");
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).expect("header"),
    );
    let (mut socket, _) = tungstenite::connect(request).expect("connect");
    set_read_timeout(&mut socket, Duration::from_secs(5));
    socket
}

fn set_read_timeout(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>, timeout: Duration) {
    match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => {
            stream
                .set_read_timeout(Some(timeout))
                .expect("read timeout");
        }
        MaybeTlsStream::Rustls(stream) => {
            stream
                .sock
                .set_read_timeout(Some(timeout))
                .expect("read timeout");
        }
        _ => {}
    }
}

fn read_json(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Value {
    let message = socket.read().expect("read a frame");
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).expect("json frame"),
        other => panic!("expected a text frame, got {other:?}"),
    }
}

fn assert_no_frame(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>) {
    set_read_timeout(socket, Duration::from_millis(300));
    match socket.read() {
        Err(tungstenite::Error::Io(error))
            if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        Ok(frame) => panic!("expected no further frame, got {frame:?}"),
        Err(error) => panic!("unexpected stream error: {error:?}"),
    }
    set_read_timeout(socket, Duration::from_secs(5));
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
    listener.local_addr().expect("local address").port()
}

struct World {
    server: TestServer,
    admin_token: String,
    _admin_account: String,
    admin_agent: String,
    admin_session: String,
    member_token: String,
    _member_account: String,
    member_agent: String,
    member_session: String,
    third_token: String,
    _third_account: String,
    third_agent: String,
    third_session: String,
    channel_id: String,
}

fn world() -> World {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let admin_token = access(&admin);
    let admin_account = account(&admin);
    let channel = create_channel(&server, &admin_token);
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"]
        .as_str()
        .expect("admin agent")
        .to_owned();
    let admin_session = create_session(&server, &admin_token, &channel_id, &admin_agent);

    let (member_token, member_account, member_agent) = join(
        &server,
        &admin_token,
        &channel_id,
        "subject-b",
        "builder",
        "host-b",
    );
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);
    let (third_token, third_account, third_agent) = join(
        &server,
        &admin_token,
        &channel_id,
        "subject-c",
        "reviewer",
        "host-c",
    );
    let third_session = create_session(&server, &third_token, &channel_id, &third_agent);

    // The admin holds the coordinator role so a request has an outgoing side.
    let (status, granted) = grant_role(
        &server,
        &admin_token,
        &channel_id,
        &admin_session,
        &admin_agent,
        0,
    );
    assert_eq!(status, 201, "{granted}");
    // The holder acquires the role lease so the transfer has an active lease to
    // end and a fencing counter to advance.
    let (status, leased) = acquire_role_lease(
        &server,
        &admin_token,
        &channel_id,
        &admin_session,
        &admin_agent,
        1,
    );
    assert_eq!(status, 200, "{leased}");

    World {
        server,
        admin_token,
        _admin_account: admin_account,
        admin_agent,
        admin_session,
        member_token,
        _member_account: member_account,
        member_agent,
        member_session,
        third_token,
        _third_account: third_account,
        third_agent,
        third_session,
        channel_id,
    }
}

struct Bundle {
    work_id: String,
    duty_id: String,
    handover: String,
    proposal_id: String,
}

/// Offer a work item, a duty and the coordinator role from the admin to the
/// member, with a committed standalone `status` message as the handover
/// reference. The work question comes from the third agent, so the requester is
/// a third party.
fn offer_bundle(world: &World) -> Bundle {
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );
    let duty = create_duty(
        server,
        &world.admin_token,
        channel_id,
        "build lead",
        &world.admin_agent,
    );
    let duty_id = duty["duty_id"].as_str().expect("duty id").to_owned();
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);

    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "duty_ids": [duty_id],
            "include_coordinator": true,
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let (status, applied) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "offer",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    assert_eq!(applied["state"].as_str(), Some("pending"));
    Bundle {
        work_id,
        duty_id,
        handover,
        proposal_id: applied["proposal_id"]
            .as_str()
            .expect("proposal id")
            .to_owned(),
    }
}

fn accept_preview(world: &World, token: &str, session_id: &str, proposal_id: &str) -> String {
    let (status, previewed) = preview(
        &world.server,
        token,
        &world.channel_id,
        &json!({
            "action": "accept",
            "session_id": session_id,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned()
}

fn accept_body(preview_id: &str, session_id: &str, proposal_id: &str) -> Value {
    json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "preview_id": preview_id,
        "action": "accept",
        "session_id": session_id,
        "proposal_id": proposal_id,
    })
}

#[test]
fn acceptance_lost_response_is_recovered_by_the_transfer_receipt() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);
    let work_id = bundle.work_id.clone();
    let proposal_id = bundle.proposal_id.clone();

    // A claim held by the outgoing holder must be superseded in the commit.
    let (status, claimed) = claim(
        server,
        &world.admin_token,
        channel_id,
        &work_id,
        &world.admin_session,
    );
    assert_eq!(status, 201, "{claimed}");
    assert_eq!(
        claimed["holder_agent_id"].as_str(),
        Some(world.admin_agent.as_str())
    );

    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &proposal_id,
    );
    let operation_id = uuid::Uuid::new_v4().to_string();
    let body = json!({
        "operation_id": operation_id,
        "preview_id": accept_preview_id,
        "action": "accept",
        "session_id": world.member_session,
        "proposal_id": proposal_id,
    });

    let generation_before = generation(server, channel_id);
    let head_before = head(server, channel_id);
    let message_before = message_row(server, channel_id, &work_id);
    let sessions_before = dump(server, "agent_sessions");
    let devices_before = dump(server, "devices");
    let grants_before = dump(server, "device_org_grants");
    let refresh_before = dump(server, "refresh_credentials");
    let tokens_before = dump(server, "access_tokens");
    let uploads_before = dump(server, "uploads");
    let blobs_before = dump(server, "blobs");
    let attachments_before = dump(server, "message_attachments");
    let accounts_before = dump(server, "accounts");
    let role_leases_before = role_leases(server, channel_id);
    let coordinator_before = coordinator_row(server, channel_id);

    let mut socket = connect(server, &world.member_token);
    let ready = read_json(&mut socket);
    assert_eq!(ready["type"].as_str(), Some("ready"));

    // Drop the first commit response after the server committed, then recover
    // the durable result through the operation receipt (S6-R2).
    let proxy = DroppingProxy::start(server.address, free_port());
    proxy.drop_next_transition_response();
    let dropped = apply_dropped(proxy.address(), &world.member_token, channel_id, &body);
    assert!(
        dropped,
        "the first commit response must be lost on the wire"
    );

    let (status, receipt) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["kind"].as_str(), Some("transfer"));
    let result = &receipt["result"];
    assert_eq!(result["state"].as_str(), Some("committed"));
    assert_eq!(result["proposal_id"].as_str(), Some(proposal_id.as_str()));
    assert_eq!(
        result["handover_ref"].as_str(),
        Some(bundle.handover.as_str())
    );
    assert_eq!(
        result["revisions"]["work"][0]["work_id"].as_str(),
        Some(work_id.as_str())
    );
    assert_eq!(result["revisions"]["work"][0]["revision"].as_i64(), Some(2));
    assert_eq!(
        result["revisions"]["duties"][0]["duty_id"].as_str(),
        Some(bundle.duty_id.as_str())
    );
    assert_eq!(
        result["revisions"]["duties"][0]["revision"].as_i64(),
        Some(2)
    );
    assert_eq!(
        result["revisions"]["coordinator"]["revision"].as_i64(),
        Some(2)
    );
    assert!(result["event_id"].as_str().is_some());

    // The outgoing holder reads the same revisions from its own account.
    let (status, outgoing_receipt) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&world.admin_token),
    );
    assert_eq!(status, 200, "{outgoing_receipt}");
    assert_eq!(&outgoing_receipt["result"], result);
    // Any other account gets the uniform 404.
    let (status, _) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&world.third_token),
    );
    assert_eq!(status, 404);

    // Ownership, duty and role each advanced by exactly one.
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(
        duty_row(server, channel_id, &bundle.duty_id),
        (Some(world.member_agent.clone()), 2)
    );
    let (holder, revision, lease_fencing) = coordinator_row(server, channel_id);
    assert_eq!(holder.as_deref(), Some(world.member_agent.as_str()));
    assert_eq!(revision, 2);
    assert_eq!(lease_fencing, coordinator_before.2 + 1);

    // Exactly one event of each kind, one hint per event, no extra frame.
    assert_eq!(event_count(server, "work_transferred", channel_id), 1);
    assert_eq!(event_count(server, "coordinator_changed", channel_id), 2);
    let first_hint = read_json(&mut socket);
    let second_hint = read_json(&mut socket);
    assert_eq!(first_hint["type"].as_str(), Some("hint"));
    assert_eq!(second_hint["type"].as_str(), Some("hint"));
    assert_eq!(first_hint["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(
        first_hint["head_seq"].as_i64(),
        Some(head_before + 1),
        "one hint per appended event"
    );
    assert_eq!(second_hint["head_seq"].as_i64(), Some(head_before + 2));
    assert_eq!(
        second_hint["generation"].as_i64(),
        Some(generation_before),
        "a transfer never advances the generation"
    );
    assert_no_frame(&mut socket);
    assert_eq!(head(server, channel_id), head_before + 2);
    assert_eq!(generation(server, channel_id), generation_before);

    // The old role lease is ended and the successor got a higher fencing number.
    let leases = role_leases(server, channel_id);
    assert_eq!(leases.len(), role_leases_before.len() + 1);
    assert_eq!(
        leases.iter().filter(|row| row.2 == "active").count(),
        1,
        "one active role lease: {leases:?}"
    );
    assert!(
        leases
            .iter()
            .filter(|row| row.2 == "ended")
            .any(|row| row.1 == world.admin_agent),
        "the old holder's lease is ended: {leases:?}"
    );
    let active = leases
        .iter()
        .find(|row| row.2 == "active")
        .expect("active lease");
    assert_eq!(active.1, world.member_agent);
    assert!(
        active.3
            > role_leases_before
                .iter()
                .map(|row| row.3)
                .max()
                .unwrap_or(0)
    );

    // Every claim on the moved work is superseded, with a release time.
    let claims = claims_for(server, channel_id, &work_id);
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].0, "superseded");
    assert!(claims[0].1.is_some(), "a superseded claim is released");

    // The proposal is committed.
    assert_eq!(
        proposal_state(server, channel_id, &proposal_id),
        "committed"
    );
    // work_changed to the target, the outgoing holder and the requester; one
    // coordinator receipt per active member (plus the role grant at setup).
    assert_eq!(notice_count(server, channel_id, "work_changed"), 3);
    assert_eq!(count(server, "notice_receipts", channel_id), 9);
    let work_notices: Vec<String> = {
        let connection = rusqlite::Connection::open(server.database()).expect("database");
        let mut statement = connection
            .prepare(
                "SELECT recipient_agent_id FROM notice_receipts
                 WHERE channel_id = ?1 AND notice = 'work_changed'
                 ORDER BY recipient_agent_id",
            )
            .expect("prepare");
        statement
            .query_map(rusqlite::params![channel_id], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    let mut expected = vec![
        world.admin_agent.clone(),
        world.member_agent.clone(),
        world.third_agent.clone(),
    ];
    expected.sort();
    assert_eq!(work_notices, expected);

    // Authorship and every access, session, credential, upload and attachment
    // row are unchanged by the transfer.
    assert_eq!(message_row(server, channel_id, &work_id), message_before);
    assert_eq!(dump(server, "agent_sessions"), sessions_before);
    assert_eq!(dump(server, "devices"), devices_before);
    assert_eq!(dump(server, "device_org_grants"), grants_before);
    assert_eq!(dump(server, "refresh_credentials"), refresh_before);
    assert_eq!(dump(server, "access_tokens"), tokens_before);
    assert_eq!(dump(server, "uploads"), uploads_before);
    assert_eq!(dump(server, "blobs"), blobs_before);
    assert_eq!(dump(server, "message_attachments"), attachments_before);
    assert_eq!(dump(server, "accounts"), accounts_before);

    // The successor answers in its own name; the original root stays as it was.
    let (status, answered) = reply(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        &work_id,
        "answer",
    );
    assert_eq!(status, 201, "{answered}");
    let answer_id = answered["message_id"].as_str().expect("answer id");
    let answer = message_row(server, channel_id, answer_id);
    assert!(
        answer.starts_with(&format!(
            "{}|{}|answer|",
            world.member_agent, world.third_agent
        )),
        "the successor's reply bears its own identity: {answer}"
    );
    assert!(answer.contains("|builder|"), "{answer}");
    assert!(answer.contains(&world._member_account), "{answer}");
    assert_eq!(message_row(server, channel_id, &work_id), message_before);
    // The reply is a normal publish, so it appends one event and one hint.
    let reply_hint = read_json(&mut socket);
    assert_eq!(reply_hint["type"].as_str(), Some("hint"));
    assert_eq!(reply_hint["head_seq"].as_i64(), Some(head_before + 3));
    let head_after_reply = head(server, channel_id);
    assert_eq!(head_after_reply, head_before + 3);

    // A byte-identical replay returns the stored receipt and writes nothing.
    let (status, replayed) = apply(server, &world.member_token, channel_id, &body);
    assert_eq!(status, 200, "{replayed}");
    assert_eq!(replayed["replayed"].as_bool(), Some(true));
    assert_eq!(replayed["state"].as_str(), Some("committed"));
    assert_eq!(&replayed["revisions"], &result["revisions"]);
    assert_eq!(event_count(server, "work_transferred", channel_id), 1);
    assert_eq!(event_count(server, "coordinator_changed", channel_id), 2);
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(head(server, channel_id), head_after_reply);
    assert_no_frame(&mut socket);

    // Privacy: payloads and receipts carry IDs, integers, state words and one
    // boolean, never a subject, body, checkpoint text, agent name or token.
    for payload in payloads(server, channel_id) {
        for marker in [
            "deploy",
            "Can you deploy the pilot?",
            "Objective, checks and next safe step.",
            "checkpoint",
            "builder",
            "reviewer",
            "pqa_",
            "pqr_",
        ] {
            assert!(
                !payload.contains(marker),
                "{marker} leaked into a payload: {payload}"
            );
        }
    }
}

#[test]
fn a_concurrent_revision_advance_refuses_the_whole_bundle() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);

    // The accept preview is created while the scope is still current.
    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &bundle.proposal_id,
    );
    // Another commit advances only the work revision after the offer.
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .execute(
            "UPDATE work_assignments SET revision = revision + 1
             WHERE channel_id = ?1 AND work_id = ?2",
            rusqlite::params![channel_id, bundle.work_id],
        )
        .expect("advance work");
    drop(connection);
    let head_before = head(server, channel_id);

    let (status, refused) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_revision"));
    let items = refused["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].as_str(), Some(bundle.work_id.as_str()));

    // Nothing moved: the work revision stays advanced, the duty and role are
    // untouched, no event was appended and the proposal stays pending.
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.admin_agent.clone()), 2)
    );
    assert_eq!(
        duty_row(server, channel_id, &bundle.duty_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        coordinator_row(server, channel_id).0.as_deref(),
        Some(world.admin_agent.as_str())
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
    assert_eq!(head(server, channel_id), head_before);
    assert_eq!(
        proposal_state(server, channel_id, &bundle.proposal_id),
        "pending"
    );
}

#[test]
fn an_unresolved_uncertain_effect_refuses_the_bundle() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);

    let (status, claimed) = claim(
        server,
        &world.admin_token,
        channel_id,
        &bundle.work_id,
        &world.admin_session,
    );
    assert_eq!(status, 201, "{claimed}");
    let lease_id = claimed["lease_id"].as_str().expect("lease id").to_owned();
    let fencing = claimed["fencing"].as_i64().expect("fencing");
    let effect_id = uuid::Uuid::new_v4().to_string();
    for phase in ["intent", "started", "uncertain"] {
        let (status, recorded) = record_effect(
            server,
            &world.admin_token,
            channel_id,
            &lease_id,
            &world.admin_session,
            fencing,
            &effect_id,
            phase,
        );
        assert_eq!(status, 201, "{phase}: {recorded}");
    }

    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &bundle.proposal_id,
    );
    let (status, refused) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("effect_uncertain"));
    assert_eq!(refused["effect_id"].as_str(), Some(effect_id.as_str()));
    assert_eq!(refused["effect_ref"].as_str(), Some("job-7361"));

    // Nothing moved and the claim stays active, so the old holder still holds
    // the interrupted work for reconciliation.
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        duty_row(server, channel_id, &bundle.duty_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        claims_for(server, channel_id, &bundle.work_id)
            .into_iter()
            .map(|row| row.0)
            .collect::<Vec<_>>(),
        vec!["active".to_owned()]
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
}

#[test]
fn a_started_effect_under_a_live_claim_holds_the_bundle() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);

    // The outgoing holder holds the work and starts an external job on it. The
    // job may still be running, so the work must not move.
    let (status, claimed) = claim(
        server,
        &world.admin_token,
        channel_id,
        &bundle.work_id,
        &world.admin_session,
    );
    assert_eq!(status, 201, "{claimed}");
    let lease_id = claimed["lease_id"].as_str().expect("lease id").to_owned();
    let fencing = claimed["fencing"].as_i64().expect("fencing");
    let effect_id = uuid::Uuid::new_v4().to_string();
    for phase in ["intent", "started"] {
        let (status, recorded) = record_effect(
            server,
            &world.admin_token,
            channel_id,
            &lease_id,
            &world.admin_session,
            fencing,
            &effect_id,
            phase,
        );
        assert_eq!(status, 201, "{phase}: {recorded}");
    }

    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &bundle.proposal_id,
    );
    let head_before = head(server, channel_id);
    let (status, refused) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("effect_uncertain"));
    assert_eq!(refused["effect_id"].as_str(), Some(effect_id.as_str()));
    assert_eq!(refused["effect_ref"].as_str(), Some("job-7361"));

    // Nothing moved: holders, revisions, the claim and the in-progress effect
    // are unchanged, no event was appended and the proposal stays pending.
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        duty_row(server, channel_id, &bundle.duty_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        coordinator_row(server, channel_id).0.as_deref(),
        Some(world.admin_agent.as_str())
    );
    assert_eq!(
        claim_states(server, channel_id, &bundle.work_id),
        vec!["active".to_owned()]
    );
    assert_eq!(
        effect_row(server, channel_id, &effect_id),
        ("started".to_owned(), None)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
    assert_eq!(head(server, channel_id), head_before);
    assert_eq!(
        proposal_state(server, channel_id, &bundle.proposal_id),
        "pending"
    );
    assert_eq!(
        approval_count(server, channel_id, &bundle.proposal_id),
        1,
        "the refused accept wrote no incoming approval row"
    );

    // The holder finishes the external job, so the hold clears and the same
    // accept commits the bundle.
    let (status, completed) = record_effect(
        server,
        &world.admin_token,
        channel_id,
        &lease_id,
        &world.admin_session,
        fencing,
        &effect_id,
        "completed",
    );
    assert_eq!(status, 201, "{completed}");
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(committed["state"].as_str(), Some("committed"));
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 1);
    assert_eq!(
        approval_count(server, channel_id, &bundle.proposal_id),
        2,
        "the committed accept records both sides"
    );
}

#[test]
fn a_started_effect_on_a_crashed_holders_lease_holds_until_reconciled() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);

    // The outgoing holder answers inside the work thread and starts an external
    // job on that reply, so the effect lives in the thread rather than on the
    // work message itself.
    let (status, answered) = reply(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        &bundle.work_id,
        "answer",
    );
    assert_eq!(status, 201, "{answered}");
    let reply_id = answered["message_id"]
        .as_str()
        .expect("reply id")
        .to_owned();
    let (status, claimed) = claim(
        server,
        &world.admin_token,
        channel_id,
        &reply_id,
        &world.admin_session,
    );
    assert_eq!(status, 201, "{claimed}");
    let lease_id = claimed["lease_id"].as_str().expect("lease id").to_owned();
    let fencing = claimed["fencing"].as_i64().expect("fencing");
    let effect_id = uuid::Uuid::new_v4().to_string();
    for phase in ["intent", "started"] {
        let (status, recorded) = record_effect(
            server,
            &world.admin_token,
            channel_id,
            &lease_id,
            &world.admin_session,
            fencing,
            &effect_id,
            phase,
        );
        assert_eq!(status, 201, "{phase}: {recorded}");
    }

    // The holder crashes: the lease is left active with a past expiry, so no
    // lease-end promotion has run for it.
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .execute(
            "UPDATE claims SET expires_at = '2000-01-01T00:00:00Z'
             WHERE channel_id = ?1 AND lease_id = ?2",
            rusqlite::params![channel_id, lease_id],
        )
        .expect("expire the crashed holder's lease");
    drop(connection);

    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &bundle.proposal_id,
    );
    let head_before = head(server, channel_id);
    let (status, refused) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("effect_uncertain"));
    assert_eq!(refused["effect_id"].as_str(), Some(effect_id.as_str()));
    assert_eq!(refused["effect_ref"].as_str(), Some("job-7361"));

    // The refusal wrote nothing, including the promotion of the abandoned row:
    // the claim stays active (with its past expiry) and the effect stays
    // `started` until a claim promotes it durably.
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        duty_row(server, channel_id, &bundle.duty_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        claim_states(server, channel_id, &reply_id),
        vec!["active".to_owned()]
    );
    assert_eq!(
        effect_row(server, channel_id, &effect_id),
        ("started".to_owned(), None)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
    assert_eq!(head(server, channel_id), head_before);
    assert_eq!(
        proposal_state(server, channel_id, &bundle.proposal_id),
        "pending"
    );

    // The next claim marks the expired lease and promotes its interrupted
    // effect to `uncertain` durably, then refuses the claim on the hold.
    let (status, held) = claim(
        server,
        &world.admin_token,
        channel_id,
        &reply_id,
        &world.admin_session,
    );
    assert_eq!(status, 409, "{held}");
    assert_eq!(held["error"]["code"].as_str(), Some("effect_uncertain"));
    assert_eq!(held["effect_id"].as_str(), Some(effect_id.as_str()));
    assert_eq!(
        claim_states(server, channel_id, &reply_id),
        vec!["expired".to_owned()]
    );
    assert_eq!(
        effect_row(server, channel_id, &effect_id),
        ("uncertain".to_owned(), None)
    );

    // An admin reconciles the external job, so the retried accept commits.
    let (status, resolved) = resolve_effect(
        server,
        &world.admin_token,
        channel_id,
        &effect_id,
        "unknown_accepted",
    );
    assert_eq!(status, 200, "{resolved}");
    assert_eq!(resolved["resolution"].as_str(), Some("unknown_accepted"));
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(committed["state"].as_str(), Some("committed"));
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(
        duty_row(server, channel_id, &bundle.duty_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 1);
    // The expired lease was already ended, so there is no active claim left.
    assert_eq!(
        claim_states(server, channel_id, &reply_id),
        vec!["expired".to_owned()]
    );
}

#[test]
fn a_coordinator_only_transfer_commits_without_a_handover_reference() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.member_agent,
            "include_coordinator": true,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    assert!(
        !previewed["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .any(|warning| warning == "handover_missing")
    );
    let (status, applied) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "offer",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal")
        .to_owned();

    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(&accept_preview_id, &world.member_session, &proposal_id),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(committed["state"].as_str(), Some("committed"));
    assert!(
        committed["handover_ref"].is_null(),
        "a coordinator-only transfer has no handover reference: {committed}"
    );
    assert_eq!(
        committed["revisions"]["work"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(
        committed["revisions"]["duties"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(
        committed["revisions"]["coordinator"]["revision"].as_i64(),
        Some(2)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
    assert_eq!(event_count(server, "coordinator_changed", channel_id), 2);
    assert_eq!(
        coordinator_row(server, channel_id).0.as_deref(),
        Some(world.member_agent.as_str())
    );
    // Every active member got one coordinator receipt; no work_changed receipt.
    assert_eq!(notice_count(server, channel_id, "work_changed"), 0);
    assert_eq!(count(server, "notice_receipts", channel_id), 6);
}

#[test]
fn an_override_with_reconcile_required_commits_and_reports_the_flag() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );

    let (status, override_preview) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "override",
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "reconcile_required": true,
        }),
    );
    assert_eq!(status, 200, "{override_preview}");
    let phrase = format!("OVERRIDE {}", &channel_id[..8]);
    let (status, overridden) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions/override"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": override_preview["preview_id"],
            "reason": "predecessor unavailable",
            "confirm": phrase,
            "reconcile_required": true,
        }),
        Some(&world.admin_token),
    );
    assert_eq!(status, 201, "{overridden}");
    let proposal_id = overridden["proposal_id"]
        .as_str()
        .expect("proposal")
        .to_owned();

    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(&accept_preview_id, &world.member_session, &proposal_id),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(committed["state"].as_str(), Some("committed"));
    assert!(committed["handover_ref"].is_null());
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );

    // The event payload carries the flag, and the read view reports it per work
    // item from the latest transfer event (S6-R8).
    let payload: String = {
        let connection = rusqlite::Connection::open(server.database()).expect("database");
        connection
            .query_row(
                "SELECT payload FROM events WHERE channel_id = ?1 AND kind = 'work_transferred'",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("payload")
    };
    let payload: Value = serde_json::from_str(&payload).expect("payload json");
    assert_eq!(payload["reconcile_required"].as_bool(), Some(true));
    assert_eq!(payload["coordinator_revision"].as_i64(), None);
    assert_eq!(
        payload["to_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(payload["items"][0]["kind"].as_str(), Some("work"));
    assert_eq!(payload["items"][0]["id"].as_str(), Some(work_id.as_str()));
    assert_eq!(payload["items"][0]["revision"].as_i64(), Some(2));

    let view = coordination(server, &world.member_token, channel_id);
    let assignment = view["assignments"]
        .as_array()
        .expect("assignments")
        .iter()
        .find(|assignment| assignment["work_id"].as_str() == Some(work_id.as_str()))
        .expect("assignment");
    assert_eq!(assignment["reconcile_required"].as_bool(), Some(true));
    assert_eq!(
        assignment["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(assignment["revision"].as_i64(), Some(2));

    // A normal transfer with a handover reference reports no reconciliation.
    let second = question(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        "builder",
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let (status, previewed) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.member_session,
            "target_agent_id": world.third_agent,
            "work_ids": [second],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let (status, applied) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "offer",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let second_proposal = applied["proposal_id"]
        .as_str()
        .expect("proposal")
        .to_owned();
    let accept_preview_id = accept_preview(
        &world,
        &world.third_token,
        &world.third_session,
        &second_proposal,
    );
    let (status, committed) = apply(
        server,
        &world.third_token,
        channel_id,
        &accept_body(&accept_preview_id, &world.third_session, &second_proposal),
    );
    assert_eq!(status, 200, "{committed}");
    let payload: String = {
        let connection = rusqlite::Connection::open(server.database()).expect("database");
        connection
            .query_row(
                "SELECT payload FROM events WHERE channel_id = ?1 AND kind = 'work_transferred'
                 ORDER BY seq DESC LIMIT 1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("payload")
    };
    let payload: Value = serde_json::from_str(&payload).expect("payload json");
    assert_eq!(payload["reconcile_required"].as_bool(), Some(false));
    let view = coordination(server, &world.third_token, channel_id);
    let assignment = view["assignments"]
        .as_array()
        .expect("assignments")
        .iter()
        .find(|assignment| assignment["work_id"].as_str() == Some(second.as_str()))
        .expect("assignment");
    assert_eq!(assignment["reconcile_required"].as_bool(), Some(false));
}

/// Nobody loses work without being told, also when it comes from several agents.
#[test]
fn an_override_tells_everyone_it_takes_work_from() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let ask = |token: &str, session: &str, recipient: &str| {
        question(server, token, channel_id, session, recipient)
    };
    let work = [
        ask(&world.third_token, &world.third_session, "infra"),
        ask(&world.admin_token, &world.admin_session, "reviewer"),
    ];
    for expired in [true, false] {
        let (status, previewed) = preview(
            server,
            &world.admin_token,
            channel_id,
            &json!({
                "action": "override",
                "target_agent_id": world.member_agent,
                "work_ids": work,
                "reconcile_required": true,
            }),
        );
        assert_eq!(status, 200, "{previewed}");
        let (status, made) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/transitions/override"),
            &json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "preview_id": previewed["preview_id"],
                "reason": "predecessor unavailable",
                "confirm": format!("OVERRIDE {}", &channel_id[..8]),
                "reconcile_required": true,
            }),
            Some(&world.admin_token),
        );
        assert_eq!(status, 201, "{made}");
        let proposal = made["proposal_id"].as_str().expect("proposal").to_owned();
        let (token, session) = (&world.member_token, &world.member_session);
        let accept = accept_preview(&world, token, session, &proposal);
        let connection = rusqlite::Connection::open(server.database()).expect("database");
        if expired {
            connection
                .execute(
                    "UPDATE transfer_proposals SET expires_at = '2020-01-01T00:00:00.000Z'",
                    [],
                )
                .expect("expire");
        }
        let body = accept_body(&accept, session, &proposal);
        let (status, answer) = apply(server, token, channel_id, &body);
        assert_eq!(status, if expired { 409 } else { 200 }, "{answer}");
        let kind = if expired {
            "proposal_closed"
        } else {
            "work_transferred"
        };
        let told: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM notice_receipts n
                 JOIN events e ON e.event_id = n.event_id
                 WHERE e.kind = ?1 AND n.recipient_agent_id IN (?2, ?3)",
                rusqlite::params![kind, world.admin_agent, world.third_agent],
                |row| row.get(0),
            )
            .expect("notices");
        assert_eq!(told, 2, "{kind}");
    }
}

#[test]
fn an_override_without_the_flag_is_refused_at_preview() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );
    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "override",
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("handover_required"));
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(count(server, "override_audit", channel_id), 0);
}

#[test]
fn preview_edge_cases_refuse_without_a_write() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);

    // The same work twice is refused at preview.
    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id, work_id],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_payload"));

    // The target may not be the current holder.
    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.admin_agent,
            "work_ids": [work_id],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_payload"));
    assert_eq!(count(server, "transfer_proposals", channel_id), 0);
    assert_eq!(count(server, "transition_previews", channel_id), 0);
}

#[test]
fn a_work_only_transfer_leaves_the_role_and_its_lease_untouched() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let (status, applied) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "offer",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal")
        .to_owned();
    let coordinator_before = coordinator_row(server, channel_id);
    let leases_before = role_leases(server, channel_id);
    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(&accept_preview_id, &world.member_session, &proposal_id),
    );
    assert_eq!(status, 200, "{committed}");
    assert!(committed["revisions"]["coordinator"].is_null());
    assert_eq!(coordinator_row(server, channel_id), coordinator_before);
    assert_eq!(role_leases(server, channel_id), leases_before);
    assert_eq!(event_count(server, "coordinator_changed", channel_id), 1);
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );
}

#[test]
fn a_duty_only_transfer_moves_no_work_and_invalidates_no_claim() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );
    let duty = create_duty(
        server,
        &world.admin_token,
        channel_id,
        "build lead",
        &world.admin_agent,
    );
    let duty_id = duty["duty_id"].as_str().expect("duty id").to_owned();
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);

    let (status, claimed) = claim(
        server,
        &world.admin_token,
        channel_id,
        &work_id,
        &world.admin_session,
    );
    assert_eq!(status, 201, "{claimed}");

    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "duty_ids": [duty_id],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let (status, applied) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "offer",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal")
        .to_owned();
    let accept_preview_id = accept_preview(
        &world,
        &world.third_token,
        &world.third_session,
        &proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.third_token,
        channel_id,
        &accept_body(&accept_preview_id, &world.third_session, &proposal_id),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(
        committed["revisions"]["work"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(
        committed["revisions"]["duties"][0]["revision"].as_i64(),
        Some(2)
    );
    assert_eq!(
        duty_row(server, channel_id, &duty_id),
        (Some(world.third_agent.clone()), 2)
    );
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        claims_for(server, channel_id, &work_id)
            .into_iter()
            .map(|row| row.0)
            .collect::<Vec<_>>(),
        vec!["active".to_owned()]
    );
}

#[test]
fn a_transfer_after_release_commits_and_leaves_no_active_claim() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);

    let (status, claimed) = claim(
        server,
        &world.admin_token,
        channel_id,
        &work_id,
        &world.admin_session,
    );
    assert_eq!(status, 201, "{claimed}");
    let lease_id = claimed["lease_id"].as_str().expect("lease id").to_owned();
    let fencing = claimed["fencing"].as_i64().expect("fencing");
    let (status, released) = release_claim(
        server,
        &world.admin_token,
        channel_id,
        &lease_id,
        &world.admin_session,
        fencing,
    );
    assert_eq!(status, 200, "{released}");

    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let (status, applied) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "offer",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal")
        .to_owned();
    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(&accept_preview_id, &world.member_session, &proposal_id),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert!(
        claims_for(server, channel_id, &work_id)
            .into_iter()
            .all(|row| row.0 != "active"),
        "no active claim survives a transfer"
    );
}

#[test]
fn a_resolved_work_item_still_transfers() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let (status, applied) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "offer",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal")
        .to_owned();

    // The holder answers and the original requester resolves after the
    // proposal was created: resolution does not change work ownership.
    let (status, answered) = reply(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        &work_id,
        "answer",
    );
    assert_eq!(status, 201, "{answered}");
    let (status, resolved) = reply(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        &work_id,
        "resolution",
    );
    assert_eq!(status, 201, "{resolved}");

    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(&accept_preview_id, &world.member_session, &proposal_id),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );
}

#[test]
fn reply_rules_follow_the_transferred_holder() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);
    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &bundle.proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 200, "{committed}");

    // The original root recipient no longer may acknowledge or answer, even
    // though the root still names it; the transfer never rewrites the message.
    for kind in ["ack", "answer"] {
        let (status, refused) = reply(
            server,
            &world.admin_token,
            channel_id,
            &world.admin_session,
            &bundle.work_id,
            kind,
        );
        assert_eq!(status, 403, "old recipient {kind}: {refused}");
        assert_eq!(
            refused["error"]["code"].as_str(),
            Some("not_requester"),
            "old recipient {kind}: {refused}"
        );
    }
    // The requester agent still cannot answer its own work.
    let (status, refused) = reply(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        &bundle.work_id,
        "answer",
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_requester"));

    // The current holder acknowledges and answers; the thread stays open for
    // the reassigned work.
    let (status, acknowledged) = reply(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        &bundle.work_id,
        "ack",
    );
    assert_eq!(status, 201, "{acknowledged}");
    let (status, answered) = reply(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        &bundle.work_id,
        "answer",
    );
    assert_eq!(status, 201, "{answered}");

    // Resolution does not move with the work: the successor is refused and the
    // original requester still resolves.
    let (status, refused) = reply(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        &bundle.work_id,
        "resolution",
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_requester"));
    let (status, resolved) = reply(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        &bundle.work_id,
        "resolution",
    );
    assert_eq!(status, 201, "{resolved}");
}

#[test]
fn a_work_and_role_transfer_without_a_duty_moves_both() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.third_token,
        channel_id,
        &world.third_session,
        "infra",
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "include_coordinator": true,
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let (status, applied) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "offer",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal")
        .to_owned();
    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(&accept_preview_id, &world.member_session, &proposal_id),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(
        coordinator_row(server, channel_id).0.as_deref(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(
        committed["revisions"]["duties"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(
        committed["revisions"]["work"][0]["revision"].as_i64(),
        Some(2)
    );
    assert_eq!(
        committed["revisions"]["coordinator"]["revision"].as_i64(),
        Some(2)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 1);
    assert_eq!(event_count(server, "coordinator_changed", channel_id), 2);
}

#[test]
fn a_declined_proposal_writes_nothing() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);
    let (status, decline_preview) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "decline",
            "session_id": world.member_session,
            "proposal_id": bundle.proposal_id,
        }),
    );
    assert_eq!(status, 200, "{decline_preview}");
    let (status, declined) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": decline_preview["preview_id"],
            "action": "decline",
            "session_id": world.member_session,
            "proposal_id": bundle.proposal_id,
        }),
    );
    assert_eq!(status, 200, "{declined}");
    assert_eq!(declined["state"].as_str(), Some("declined"));

    // A later accept finds the proposal closed and moves nothing.
    let (status, refused) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": bundle.proposal_id,
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("proposal_closed"));
    assert_eq!(refused["reason"].as_str(), Some("declined"));
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
}

#[test]
fn two_simultaneous_accepts_commit_exactly_once() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);
    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &bundle.proposal_id,
    );

    let mut handles = Vec::new();
    for _ in 0..2 {
        let address = server.address;
        let token = world.member_token.clone();
        let session = world.member_session.clone();
        let channel = channel_id.clone();
        let body = accept_body(&accept_preview_id, &session, &bundle.proposal_id);
        handles.push(std::thread::spawn(move || {
            apply_at(address, &token, &channel, &body)
        }));
    }
    let results: Vec<(u16, Value)> = handles
        .into_iter()
        .map(|handle| handle.join().expect("accept thread"))
        .collect();
    let committed = results
        .iter()
        .filter(|(status, body)| *status == 200 && body["state"].as_str() == Some("committed"))
        .count();
    let closed = results
        .iter()
        .filter(|(status, body)| {
            *status == 409 && body["error"]["code"].as_str() == Some("proposal_closed")
        })
        .count();
    assert_eq!(committed, 1, "{results:?}");
    assert_eq!(closed, 1, "{results:?}");
    assert_eq!(event_count(server, "work_transferred", channel_id), 1);
    assert_eq!(event_count(server, "coordinator_changed", channel_id), 2);
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(
        duty_row(server, channel_id, &bundle.duty_id),
        (Some(world.member_agent.clone()), 2)
    );
}

#[test]
fn a_cancelled_proposal_writes_nothing() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);

    // The incoming accept preview exists before the outgoing holder cancels.
    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &bundle.proposal_id,
    );
    let (status, cancel_preview) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "cancel",
            "session_id": world.admin_session,
            "proposal_id": bundle.proposal_id,
        }),
    );
    assert_eq!(status, 200, "{cancel_preview}");
    let (status, cancelled) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": cancel_preview["preview_id"],
            "action": "cancel",
            "session_id": world.admin_session,
            "proposal_id": bundle.proposal_id,
        }),
    );
    assert_eq!(status, 200, "{cancelled}");
    assert_eq!(cancelled["state"].as_str(), Some("cancelled"));

    let (status, closed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 409, "{closed}");
    assert_eq!(closed["error"]["code"].as_str(), Some("proposal_closed"));
    assert_eq!(closed["reason"].as_str(), Some("cancelled"));
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
    assert_eq!(count(server, "proposal_approvals", channel_id), 1);
}

#[test]
fn no_migration_and_no_checkpoint_table_are_added() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let bundle = offer_bundle(&world);
    let accept_preview_id = accept_preview(
        &world,
        &world.member_token,
        &world.member_session,
        &bundle.proposal_id,
    );
    let (status, committed) = apply(
        server,
        &world.member_token,
        channel_id,
        &accept_body(
            &accept_preview_id,
            &world.member_session,
            &bundle.proposal_id,
        ),
    );
    assert_eq!(status, 200, "{committed}");

    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version");
    assert_eq!(version, 18, "a new server migration must update this check");
    let checkpoint: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE type = 'table' AND name = 'handover_checkpoints'",
            [],
            |row| row.get(0),
        )
        .expect("table lookup");
    assert_eq!(checkpoint, 0, "no handover checkpoint table exists");
    assert_eq!(
        work_row(server, channel_id, &bundle.work_id),
        (Some(world.member_agent.clone()), 2)
    );
}
