//! F-040 archive, restore and generation fencing on the real `postquay serve`
//! binary.
//!
//! Synthetic accounts, devices, one-use invites and a disposable
//! temporary database only. No real identity provider, channel, message,
//! backup or credential is contacted. The tests prove the preview/ticket/phrase
//! flow, the archive freeze list, lease and notice handling, the restore
//! invalidation, generation fencing, the recent-sign-in rule and that no
//! migration runs outside `serve`.

mod support;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::Duration;
use support::server::{
    OrganisationSeed, TestServer, approve, config_text, get, post, post_once, private_tempdir,
    wait_until_ready,
};
use tungstenite::WebSocket;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::Message;
use tungstenite::stream::MaybeTlsStream;

const ORG: &str = "66666666-6666-4666-8666-666666666666";
const ORG_TWO: &str = "67676767-6767-4767-8767-676767676767";
const MIB: u64 = 1024 * 1024;

fn start() -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG,
            name: "Synthetic",
            admin: "subject-a",
        },
        OrganisationSeed {
            id: ORG_TWO,
            name: "Other",
            admin: "subject-e",
        },
    ];
    std::fs::write(
        &config,
        config_text(directory.path(), "127.0.0.1:0", &seeds),
    )
    .expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange(server: &TestServer, subject: &str, hostname: &str, organisation: &str) -> Value {
    let body = json!({
        "invite": support::server::invite(server.address, subject, organisation),
        "device": {"hostname_label": hostname, "platform": "linux"},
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

fn create_channel(server: &TestServer, token: &str, name: &str, agent: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/channels",
        &json!({"name": name, "agent": agent}),
        Some(token),
    );
    assert_eq!(status, 201, "channel creation failed: {body}");
    body
}

fn invite(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    intended_account_id: &str,
    agent_name: &str,
) -> (String, String) {
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({"intended_account_id": intended_account_id, "agent_name": agent_name}),
        Some(token),
    );
    assert_eq!(status, 201, "{body}");
    let invite = body["invite"].as_str().expect("invite");
    let rest = invite.strip_prefix("postquay://").expect("invite scheme");
    let (_origin, rest) = rest.split_once("/join/").expect("join path");
    let (invite_id, secret) = rest.split_once('#').expect("invite id and secret");
    (invite_id.to_owned(), secret.to_owned())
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
    let value = exchange(server, subject, hostname, ORG);
    let token = access(&value);
    let account_id = account(&value);
    let (invite_id, secret) = invite(server, admin_token, channel_id, &account_id, agent_name);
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

fn preview(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    action: &str,
    extra: Value,
) -> (u16, Value) {
    let mut body = json!({"action": action});
    if let (Some(object), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/preview"),
        &body,
        Some(token),
    )
}

fn archive(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    ticket_id: &str,
    confirm: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/archive"),
        &json!({
            "operation_id": operation_id,
            "ticket_id": ticket_id,
            "confirm": confirm,
        }),
        Some(token),
    )
}

fn restore(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    ticket_id: &str,
    confirm: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/restore"),
        &json!({
            "operation_id": operation_id,
            "ticket_id": ticket_id,
            "confirm": confirm,
        }),
        Some(token),
    )
}

fn lifecycle_status(server: &TestServer, token: &str, channel_id: &str) -> (u16, Value) {
    get(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/lifecycle"),
        Some(token),
    )
}

fn phrase(action: &str, name: &str, channel_id: &str) -> String {
    format!(
        "{} {} {}",
        action.to_ascii_uppercase(),
        name,
        &channel_id[..8]
    )
}

fn publish(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        body,
        Some(token),
    )
}

fn question_body(
    message_id: &str,
    operation_id: &str,
    generation: i64,
    session_id: &str,
    recipient: &str,
) -> Value {
    json!({
        "message_id": message_id,
        "operation_id": operation_id,
        "generation": generation,
        "session_id": session_id,
        "kind": "question",
        "recipient": recipient,
        "subject": "deploy",
        "body": "Can you deploy the synthetic build?",
    })
}

fn claim(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    message_id: &str,
    session_id: &str,
    generation: i64,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages/{message_id}/claim"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "generation": generation,
        }),
        Some(token),
    )
}

fn renew(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    lease_id: &str,
    session_id: &str,
    fencing: i64,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/leases/{lease_id}/renew"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "fencing": fencing,
        }),
        Some(token),
    )
}

fn effect(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    lease_id: &str,
    session_id: &str,
    fencing: i64,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/leases/{lease_id}/effects"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "fencing": fencing,
            "effect_id": uuid::Uuid::new_v4().to_string(),
            "effect_ref": "synthetic-job",
            "phase": "intent",
        }),
        Some(token),
    )
}

fn coordination(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    action: &str,
    body: Value,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/coordination/{action}"),
        &body,
        Some(token),
    )
}

fn request_role(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    revision: i64,
) -> (u16, Value) {
    coordination(
        server,
        token,
        channel_id,
        "request",
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
            "revision": revision,
        }),
    )
}

fn transition_preview(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    target_agent_id: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions/preview"),
        &json!({
            "action": "offer",
            "session_id": session_id,
            "target_agent_id": target_agent_id,
        }),
        Some(token),
    )
}

fn duty(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    name: &str,
    holder: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/duties"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "name": name,
            "holder_agent_id": holder,
        }),
        Some(token),
    )
}

#[allow(clippy::too_many_arguments)] // The route inputs mirror the upload contract.
fn reserve(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    message_id: &str,
    session_id: &str,
    generation: i64,
    size: u64,
    sha: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/uploads"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "message_id": message_id,
            "generation": generation,
            "session_id": session_id,
            "manifest_index": 1,
            "name": "evidence.bin",
            "size_bytes": size,
            "sha256": sha,
        }),
        Some(token),
    )
}

fn patch_chunk(
    address: std::net::SocketAddr,
    token: &str,
    upload_id: &str,
    offset: u64,
    bytes: &[u8],
) -> (u16, Value) {
    let url = format!("http://{address}/v1/uploads/{upload_id}?offset={offset}");
    let response = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
        .patch(&url)
        .set("authorization", &format!("Bearer {token}"))
        .set("content-type", "application/octet-stream")
        .send_bytes(bytes);
    match response {
        Ok(response) => {
            let status = response.status();
            (status, support::server::read_json(response))
        }
        Err(ureq::Error::Status(status, response)) => {
            (status, support::server::read_json(response))
        }
        Err(error) => panic!("chunk failed: {error}"),
    }
}

fn chunk_bytes(offset: u64, length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| {
            let position = offset + index as u64;
            (position.wrapping_mul(31) ^ (position >> 11)) as u8
        })
        .collect()
}

fn digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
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

fn read_frame(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Value {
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

fn channel_state(server: &TestServer, channel_id: &str) -> (String, i64) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT state, generation FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("channel row")
}

fn lifecycle_row(
    server: &TestServer,
    channel_id: &str,
) -> (String, Option<String>, Option<String>, Option<i64>, i64) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT phase, archived_at, restore_deadline, archived_generation,
                    preview_revision
             FROM channel_lifecycle WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("lifecycle row")
}

fn coordinator_row(server: &TestServer, channel_id: &str) -> (Option<String>, i64) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT holder_agent_id, revision FROM channel_coordinators
             WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("coordinator row")
}

fn lease_states(server: &TestServer, channel_id: &str) -> Vec<String> {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let mut statement = connection
        .prepare(
            "SELECT state FROM coordinator_leases WHERE channel_id = ?1
             ORDER BY granted_at, lease_id",
        )
        .expect("prepare");
    statement
        .query_map(rusqlite::params![channel_id], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("states")
}

fn event_count(server: &TestServer, channel_id: &str, kind: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT count(*) FROM events WHERE channel_id = ?1 AND kind = ?2",
            rusqlite::params![channel_id, kind],
            |row| row.get(0),
        )
        .expect("event count")
}

fn ticket_consumed(server: &TestServer, ticket_id: &str) -> Option<String> {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT consumed_at FROM lifecycle_tickets WHERE ticket_id = ?1",
            rusqlite::params![ticket_id],
            |row| row.get(0),
        )
        .expect("ticket row")
}

fn audit_actions(server: &TestServer, channel_id: &str) -> Vec<String> {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let mut statement = connection
        .prepare(
            "SELECT action FROM lifecycle_audit WHERE channel_id = ?1
             ORDER BY created_at, audit_id",
        )
        .expect("prepare");
    statement
        .query_map(rusqlite::params![channel_id], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("actions")
}

/// Change somebody's role while the server runs: a restart would make its first
/// administrator one again.
fn set_role(server: &TestServer, account: &str, role: &str) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("wait for the server");
    for table in ["org_memberships", "channel_memberships"] {
        connection
            .execute(
                &format!("UPDATE {table} SET role = ?1 WHERE account_id = ?2"),
                [role, account],
            )
            .expect("role");
    }
}

fn restart_with(server: TestServer, edit: impl FnOnce(&rusqlite::Connection)) -> TestServer {
    let (status, _stderr, directory) = server.stop_keep_directory();
    assert_eq!(status.and_then(|status| status.code()), Some(0));
    {
        let connection =
            rusqlite::Connection::open(directory.path().join("server.sqlite3")).expect("database");
        edit(&connection);
    }
    let config = directory.path().join("server.toml");
    let restarted = TestServer::start(&config, directory);
    wait_until_ready(restarted.address);
    restarted
}

struct World {
    server: TestServer,
    admin_token: String,
    admin_agent: String,
    admin_session: String,
    member_token: String,
    member_account: String,
    member_agent: String,
    member_session: String,
    other_org_token: String,
    channel_id: String,
    other_channel_id: String,
    other_session: String,
    pending_invite_id: String,
    pending_secret: String,
}

fn world() -> World {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"]
        .as_str()
        .expect("admin agent")
        .to_owned();
    let admin_session = create_session(&server, &admin_token, &channel_id, &admin_agent);
    let other_channel = create_channel(&server, &admin_token, "other", "aux");
    let other_channel_id = other_channel["channel_id"]
        .as_str()
        .expect("other channel id")
        .to_owned();
    let other_agent = other_channel["agent_id"]
        .as_str()
        .expect("other agent")
        .to_owned();
    let other_session = create_session(&server, &admin_token, &other_channel_id, &other_agent);

    let (member_token, member_account, member_agent) = join(
        &server,
        &admin_token,
        &channel_id,
        "subject-b",
        "builder",
        "host-b",
    );
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);

    // An organisation member who never joined holds a pending invitation that
    // restore must revoke.
    add_member(&server, &admin_token, "subject-c");
    let pending = exchange(&server, "subject-c", "host-c", ORG);
    let pending_account = account(&pending);
    let (pending_invite_id, pending_secret) = invite(
        &server,
        &admin_token,
        &channel_id,
        &pending_account,
        "reviewer",
    );

    let other_org = exchange(&server, "subject-e", "host-e", ORG_TWO);
    let other_org_token = access(&other_org);

    World {
        server,
        admin_token,
        admin_agent,
        admin_session,
        member_token,
        member_account,
        member_agent,
        member_session,
        other_org_token,
        channel_id,
        other_channel_id,
        other_session,
        pending_invite_id,
        pending_secret,
    }
}

#[test]
fn preview_is_admin_only_and_reports_the_server_impact() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    let (status, body) = preview(server, &world.admin_token, channel_id, "archive", json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(body["channel"].as_str(), Some("pilot"));
    assert_eq!(body["phase"].as_str(), Some("open"));
    assert_eq!(body["action"].as_str(), Some("archive"));
    assert_eq!(body["generation"].as_i64(), Some(1));
    assert_eq!(body["preview_revision"].as_i64(), Some(1));
    assert_eq!(
        body["phrase"].as_str(),
        Some(phrase("archive", "pilot", channel_id).as_str())
    );
    assert_eq!(body["ticket_id"].as_str().map(str::len), Some(36));
    assert!(body["expires_at"].as_str().is_some());
    let impact = &body["impact"];
    assert!(impact["participants"].as_i64().unwrap_or(0) >= 2);
    assert!(impact["agents"].as_i64().unwrap_or(0) >= 2);
    assert_eq!(impact["messages"].as_i64(), Some(0));
    assert_eq!(impact["bytes"].as_i64(), Some(0));
    assert_eq!(impact["uploads_in_progress"].as_i64(), Some(0));
    assert_eq!(impact["active_claims"].as_i64(), Some(0));
    assert_eq!(impact["active_leases"].as_i64(), Some(0));
    assert_eq!(impact["pending_invitations"].as_i64(), Some(1));
    assert!(
        impact["devices"]
            .as_array()
            .is_some_and(|rows| rows.len() >= 2)
    );
    assert_eq!(impact["legal_hold"].as_bool(), Some(false));
    assert_eq!(impact["retention_until"], Value::Null);
    assert_eq!(impact["second_approver_required"].as_bool(), Some(false));
    assert_eq!(impact["backup_expiry"], Value::Null);
    assert_eq!(impact["backup_expiry_known"].as_bool(), Some(false));

    // A member, an agent session and another organisation are refused before
    // any write; caller-supplied identity fields are rejected.
    let (status, refused) = preview(
        server,
        &world.member_token,
        channel_id,
        "archive",
        json!({}),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));
    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        "archive",
        json!({"session_id": world.admin_session}),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("operator_forbidden")
    );
    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        "archive",
        json!({"account_id": world.member_account}),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_payload"));
    let (status, refused) = preview(
        server,
        &world.other_org_token,
        channel_id,
        "archive",
        json!({}),
    );
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_found"));
    let (status, refused) = preview(
        server,
        &world.admin_token,
        "00000000-0000-4000-8000-0000000000aa",
        "archive",
        json!({}),
    );
    assert_eq!(status, 404, "{refused}");

    // Restore needs an archived phase and the action must be known.
    let (status, refused) = preview(server, &world.admin_token, channel_id, "restore", json!({}));
    assert_eq!(status, 409, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("lifecycle_conflict")
    );
    assert_eq!(refused["phase"].as_str(), Some("open"));
    let (status, refused) = preview(server, &world.admin_token, channel_id, "destroy", json!({}));
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_payload"));
    assert_eq!(lifecycle_row(server, channel_id).0, "open");
}

#[test]
fn archive_freezes_writes_and_keeps_the_coordinator() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // The member holds the coordinator role and its lease.
    let (status, requested) = request_role(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        0,
    );
    assert_eq!(status, 201, "{requested}");
    assert_eq!(requested["revision"].as_i64(), Some(1));
    assert_eq!(
        requested["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    let coordinator_lease = requested["lease"]["lease_id"]
        .as_str()
        .expect("lease")
        .to_owned();
    let coordinator_fencing = requested["lease"]["fencing"].as_i64().expect("fencing");

    // One committed question and an active claim on it.
    let message_id = uuid::Uuid::new_v4().to_string();
    let (status, published) = publish(
        server,
        &world.admin_token,
        channel_id,
        &question_body(
            &message_id,
            &uuid::Uuid::new_v4().to_string(),
            1,
            &world.admin_session,
            "builder",
        ),
    );
    assert_eq!(status, 201, "{published}");
    let (status, claimed) = claim(
        server,
        &world.member_token,
        channel_id,
        &message_id,
        &world.member_session,
        1,
    );
    assert_eq!(status, 201, "{claimed}");
    let claim_lease = claimed["lease_id"].as_str().expect("lease").to_owned();
    let claim_fencing = claimed["fencing"].as_i64().expect("fencing");
    let (status, recorded) = effect(
        server,
        &world.member_token,
        channel_id,
        &claim_lease,
        &world.member_session,
        claim_fencing,
    );
    assert_eq!(status, 201, "{recorded}");

    // Upload A is in progress; upload B is complete but unpublished.
    let in_progress_bytes = chunk_bytes(0, MIB as usize);
    let upload_message_a = uuid::Uuid::new_v4().to_string();
    let (status, reserved_a) = reserve(
        server,
        &world.admin_token,
        channel_id,
        &upload_message_a,
        &world.admin_session,
        1,
        MIB * 2,
        &digest(&{
            let mut bytes = chunk_bytes(0, MIB as usize);
            bytes.extend(chunk_bytes(MIB, MIB as usize));
            bytes
        }),
    );
    assert_eq!(status, 201, "{reserved_a}");
    let upload_a = reserved_a["upload_id"].as_str().expect("upload").to_owned();
    let (status, chunked) = patch_chunk(
        server.address,
        &world.admin_token,
        &upload_a,
        0,
        &in_progress_bytes,
    );
    assert_eq!(status, 200, "{chunked}");
    assert_eq!(chunked["offset"].as_u64(), Some(MIB));

    let completed_bytes = chunk_bytes(0, 4096);
    let completed_sha = digest(&completed_bytes);
    let upload_message_b = uuid::Uuid::new_v4().to_string();
    let (status, reserved_b) = reserve(
        server,
        &world.admin_token,
        channel_id,
        &upload_message_b,
        &world.admin_session,
        1,
        4096,
        &completed_sha,
    );
    assert_eq!(status, 201, "{reserved_b}");
    let upload_b = reserved_b["upload_id"].as_str().expect("upload").to_owned();
    let (status, chunked) = patch_chunk(
        server.address,
        &world.admin_token,
        &upload_b,
        0,
        &completed_bytes,
    );
    assert_eq!(status, 200, "{chunked}");
    let (status, completed) = post(
        server.address,
        &format!("/v1/uploads/{upload_b}/complete"),
        &json!({}),
        Some(&world.admin_token),
    );
    assert_eq!(status, 200, "{completed}");

    let notices_before = count(server, "notice_receipts", channel_id);
    let mut socket = connect(server, &world.admin_token);
    let ready = read_frame(&mut socket);
    assert_eq!(ready["type"].as_str(), Some("ready"));

    let (status, previewed) = preview(server, &world.admin_token, channel_id, "archive", json!({}));
    assert_eq!(status, 200, "{previewed}");
    let ticket_id = previewed["ticket_id"].as_str().expect("ticket").to_owned();
    let confirm = previewed["phrase"].as_str().expect("phrase").to_owned();

    // A wrong phrase writes nothing and does not consume the ticket.
    let operation = uuid::Uuid::new_v4().to_string();
    let (status, refused) = archive(
        server,
        &world.admin_token,
        channel_id,
        &operation,
        &ticket_id,
        "ARCHIVE pilot wrong",
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("confirmation_required")
    );
    assert_eq!(channel_state(server, channel_id), ("open".to_owned(), 1));
    assert_eq!(event_count(server, channel_id, "channel_archived"), 0);
    assert_eq!(ticket_consumed(server, &ticket_id), None);

    let (status, archived) = archive(
        server,
        &world.admin_token,
        channel_id,
        &operation,
        &ticket_id,
        &confirm,
    );
    assert_eq!(status, 200, "{archived}");
    assert_eq!(archived["state"].as_str(), Some("archived"));
    assert_eq!(archived["generation"].as_i64(), Some(2));
    assert_eq!(archived["replayed"].as_bool(), Some(false));
    assert!(
        archived["event_id"]
            .as_str()
            .is_some_and(|id| id.len() == 36)
    );
    let archived_at = archived["archived_at"].as_str().expect("archived_at");
    let restore_deadline = archived["restore_deadline"]
        .as_str()
        .expect("restore_deadline");
    assert!(restore_deadline > archived_at);
    assert!(ticket_consumed(server, &ticket_id).is_some());

    // Exactly seven days, computed by SQLite from the stored strings.
    let window: i64 = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT CAST(strftime('%s', restore_deadline) AS INTEGER)
                    - CAST(strftime('%s', archived_at) AS INTEGER)
             FROM channel_lifecycle WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("window");
    assert_eq!(window, 604_800);

    assert_eq!(
        channel_state(server, channel_id),
        ("archived".to_owned(), 2)
    );
    assert_eq!(
        lifecycle_row(server, channel_id),
        (
            "archived".to_owned(),
            Some(archived_at.to_owned()),
            Some(restore_deadline.to_owned()),
            Some(1),
            1
        )
    );
    // Archive keeps the holder and revision, ends the lease and leaves notices.
    assert_eq!(
        coordinator_row(server, channel_id),
        (Some(world.member_agent.clone()), 1)
    );
    assert_eq!(lease_states(server, channel_id), vec!["ended".to_owned()]);
    assert_eq!(count(server, "notice_receipts", channel_id), notices_before);
    // Nobody could end these later, so they end with it. The action that was
    // under way is kept for somebody to look into.
    let database = rusqlite::Connection::open(server.database()).expect("database");
    let number = |sql: &str| -> i64 {
        database
            .query_row(sql, rusqlite::params![channel_id], |row| row.get(0))
            .expect(sql)
    };
    for open in [
        "SELECT count(*) FROM agent_sessions WHERE channel_id = ?1 AND ended_at IS NULL",
        "SELECT count(*) FROM claims WHERE channel_id = ?1 AND state = 'active'",
        "SELECT count(*) FROM claim_effects WHERE channel_id = ?1 AND phase <> 'uncertain'",
    ] {
        assert_eq!(number(open), 0, "{open}");
    }
    assert_eq!(
        number("SELECT count(*) FROM claim_effects WHERE channel_id = ?1"),
        1
    );
    drop(database);
    let (status, refused) = post(
        server.address,
        &format!("/v1/sessions/{}/heartbeat", world.member_session),
        &json!({}),
        Some(&world.member_token),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let mut actions = audit_actions(server, channel_id);
    actions.sort();
    assert_eq!(actions, vec!["archive", "preview"]);

    // One hint with the new generation, then nothing else.
    let hint = read_frame(&mut socket);
    assert_eq!(hint["type"].as_str(), Some("hint"));
    assert_eq!(hint["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(hint["generation"].as_i64(), Some(2));
    assert_no_frame(&mut socket);
    drop(socket);

    // Members still read the frozen history.
    let (status, detail) = get(
        server.address,
        &format!("/v1/channels/{channel_id}"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["state"].as_str(), Some("archived"));
    assert_eq!(detail["phase"].as_str(), Some("archived"));
    assert_eq!(detail["archived_at"].as_str(), Some(archived_at));
    assert_eq!(detail["restore_deadline"].as_str(), Some(restore_deadline));
    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{roster}");
    let (status, events) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{events}");
    // A device rebuilding from a snapshot learns the phase without the event.
    let (status, snapshot) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/snapshot"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{snapshot}");
    assert_eq!(snapshot["phase"].as_str(), Some("archived"));
    assert_eq!(snapshot["generation"].as_i64(), Some(2));
    let archived_events: Vec<&Value> = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|event| event["kind"].as_str() == Some("channel_archived"))
        .collect();
    assert_eq!(archived_events.len(), 1);
    let payload_text = archived_events[0]["payload"]
        .as_str()
        .expect("payload text");
    let payload: Value = serde_json::from_str(payload_text).expect("payload json");
    assert_eq!(payload["generation"].as_i64(), Some(2));
    assert_eq!(payload["archived_at"].as_str(), Some(archived_at));
    assert_eq!(payload["restore_deadline"].as_str(), Some(restore_deadline));
    assert_eq!(
        payload["actor_account_id"].as_str(),
        Some(world.admin_token_account().as_str())
    );

    // Every old write is refused with `channel_not_open` before any write.
    let (status, refused) = publish(
        server,
        &world.member_token,
        channel_id,
        &question_body(
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
            2,
            &world.member_session,
            "infra",
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let (status, refused) = claim(
        server,
        &world.admin_token,
        channel_id,
        &message_id,
        &world.admin_session,
        2,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let (status, refused) = renew(
        server,
        &world.member_token,
        channel_id,
        &claim_lease,
        &world.member_session,
        claim_fencing,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let (status, refused) = effect(
        server,
        &world.member_token,
        channel_id,
        &claim_lease,
        &world.member_session,
        claim_fencing,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let (status, refused) = coordination(
        server,
        &world.member_token,
        channel_id,
        "release",
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "holder_agent_id": world.member_agent,
            "revision": 1,
            "lease_id": coordinator_lease,
            "fencing": coordinator_fencing,
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let (status, refused) = transition_preview(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        &world.member_agent,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let (status, refused) = duty(
        server,
        &world.admin_token,
        channel_id,
        "deploy",
        &world.admin_agent,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));

    // The in-progress upload refuses its next chunk; the completed upload
    // cannot publish.
    let (status, refused) = patch_chunk(
        server.address,
        &world.admin_token,
        &upload_a,
        MIB,
        &chunk_bytes(MIB, MIB as usize),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let messages_before: i64 = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT count(*) FROM messages WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("messages");
    let (status, refused) = publish(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "message_id": upload_message_b,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 2,
            "session_id": world.admin_session,
            "kind": "status",
            "subject": "",
            "body": "completed but unpublished",
            "attachments": [{
                "upload_id": upload_b,
                "manifest_index": 1,
                "name": "evidence.bin",
                "size_bytes": completed_bytes.len(),
                "sha256": completed_sha,
            }],
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));
    let messages_after: i64 = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT count(*) FROM messages WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("messages");
    assert_eq!(messages_before, messages_after);

    // A second channel is unaffected.
    let (status, detail) = get(
        server.address,
        &format!("/v1/channels/{}", world.other_channel_id),
        Some(&world.admin_token),
    );
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["phase"].as_str(), Some("open"));
    assert_eq!(detail["generation"].as_i64(), Some(1));
    let (status, published) = publish(
        server,
        &world.admin_token,
        &world.other_channel_id,
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": world.other_session,
            "kind": "status",
            "subject": "",
            "body": "the other channel stays open",
        }),
    );
    assert_eq!(status, 201, "{published}");
}

impl World {
    fn admin_token_account(&self) -> String {
        let connection = rusqlite::Connection::open(self.server.database()).expect("database");
        connection
            .query_row(
                "SELECT account_id FROM channel_memberships
                 WHERE channel_id = ?1 AND role = 'admin' ORDER BY account_id LIMIT 1",
                rusqlite::params![&self.channel_id],
                |row| row.get(0),
            )
            .expect("admin account")
    }
}

#[test]
fn tickets_are_one_use_expiring_and_bound_to_the_preview_revision() {
    let world = world();
    let server = world.server;
    let channel_id = &world.channel_id;
    let (status, first) = preview(
        &server,
        &world.admin_token,
        channel_id,
        "archive",
        json!({}),
    );
    assert_eq!(status, 200, "{first}");
    let first_ticket = first["ticket_id"].as_str().expect("ticket").to_owned();
    let first_confirm = first["phrase"].as_str().expect("phrase").to_owned();
    let (status, second) = preview(
        &server,
        &world.admin_token,
        channel_id,
        "archive",
        json!({}),
    );
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["preview_revision"].as_i64(), Some(2));
    let second_ticket = second["ticket_id"].as_str().expect("ticket").to_owned();
    let second_confirm = second["phrase"].as_str().expect("phrase").to_owned();

    // The older ticket is stale because the preview revision moved.
    let (status, refused) = archive(
        &server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &first_ticket,
        &first_confirm,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(refused["reason"].as_str(), Some("revision_changed"));
    assert_eq!(channel_state(&server, channel_id), ("open".to_owned(), 1));

    // A missing ticket is refused without a write.
    let (status, refused) = archive(
        &server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        &first_confirm,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_preview"));

    // Expiry is durable and checked against the injected server clock. The
    // server is stopped before the stored rows are edited (S7-R11).
    let ticket = second_ticket.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE lifecycle_tickets SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE ticket_id = ?1",
                rusqlite::params![ticket],
            )
            .expect("expire ticket");
    });

    let (status, refused) = archive(
        &server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &second_ticket,
        &second_confirm,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(refused["reason"].as_str(), Some("expired"));
    assert_eq!(channel_state(&server, channel_id), ("open".to_owned(), 1));

    // A fresh preview still archives.
    let (status, fresh) = preview(
        &server,
        &world.admin_token,
        channel_id,
        "archive",
        json!({}),
    );
    assert_eq!(status, 200, "{fresh}");
    let ticket = fresh["ticket_id"].as_str().expect("ticket").to_owned();
    let confirm = fresh["phrase"].as_str().expect("phrase").to_owned();
    let (status, archived) = archive(
        &server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &ticket,
        &confirm,
    );
    assert_eq!(status, 200, "{archived}");
    assert_eq!(archived["state"].as_str(), Some("archived"));
}

/// The ticket and its approval do not outlive the role.
#[test]
fn who_is_no_administrator_any_more_neither_archives_nor_restores() {
    let world = world();
    let server = &world.server;
    let (token, channel_id) = (&world.admin_token, &world.channel_id);
    let account: String = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT account_id FROM channel_memberships WHERE channel_id = ?1 AND role = 'admin'",
            [channel_id],
            |row| row.get(0),
        )
        .expect("administrator");
    type Step = fn(&TestServer, &str, &str, &str, &str, &str) -> (u16, Value);
    for (action, step, before, after) in [
        ("archive", archive as Step, "open", "archived"),
        ("restore", restore as Step, "archived", "open"),
    ] {
        let (status, previewed) = preview(server, token, channel_id, action, json!({}));
        assert_eq!(status, 200, "{previewed}");
        let ticket = previewed["ticket_id"].as_str().expect("ticket").to_owned();
        let confirm = previewed["phrase"].as_str().expect("phrase").to_owned();
        let attempt = || {
            let operation = uuid::Uuid::new_v4().to_string();
            step(server, token, channel_id, &operation, &ticket, &confirm)
        };
        set_role(server, &account, "member");
        let (status, refused) = attempt();
        assert_eq!(status, 403, "{action} {refused}");
        assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));
        assert_eq!(channel_state(server, channel_id).0, before);
        set_role(server, &account, "admin");
        let (status, done) = attempt();
        assert_eq!(status, 200, "{action} {done}");
        assert_eq!(channel_state(server, channel_id).0, after);
    }
}

#[test]
fn restore_revokes_invitations_vacates_the_coordinator_and_fences_old_generations() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    let (status, requested) = request_role(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        0,
    );
    assert_eq!(status, 201, "{requested}");
    let notices_before = count(server, "notice_receipts", channel_id);

    let (status, previewed) = preview(server, &world.admin_token, channel_id, "archive", json!({}));
    assert_eq!(status, 200, "{previewed}");
    let ticket = previewed["ticket_id"].as_str().expect("ticket").to_owned();
    let confirm = previewed["phrase"].as_str().expect("phrase").to_owned();
    let archive_operation = uuid::Uuid::new_v4().to_string();
    let (status, archived) = archive(
        server,
        &world.admin_token,
        channel_id,
        &archive_operation,
        &ticket,
        &confirm,
    );
    assert_eq!(status, 200, "{archived}");
    assert_eq!(archived["generation"].as_i64(), Some(2));

    // A restore ticket must bind the archived generation and action.
    let (status, refused) = restore(
        server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &ticket,
        &confirm,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_preview"));
    let (status, restore_preview) =
        preview(server, &world.admin_token, channel_id, "restore", json!({}));
    assert_eq!(status, 200, "{restore_preview}");
    assert_eq!(restore_preview["phase"].as_str(), Some("archived"));
    assert_eq!(restore_preview["generation"].as_i64(), Some(2));
    let restore_ticket = restore_preview["ticket_id"]
        .as_str()
        .expect("ticket")
        .to_owned();
    let restore_confirm = restore_preview["phrase"]
        .as_str()
        .expect("phrase")
        .to_owned();
    assert_eq!(restore_confirm, phrase("restore", "pilot", channel_id));

    let (status, refused) = restore(
        server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &restore_ticket,
        "RESTORE pilot wrong",
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("confirmation_required")
    );

    let operation = uuid::Uuid::new_v4().to_string();
    let (status, restored) = restore(
        server,
        &world.admin_token,
        channel_id,
        &operation,
        &restore_ticket,
        &restore_confirm,
    );
    assert_eq!(status, 200, "{restored}");
    assert_eq!(restored["state"].as_str(), Some("open"));
    assert_eq!(restored["generation"].as_i64(), Some(3));
    assert_eq!(restored["invalidated_invitations"].as_i64(), Some(1));
    assert_eq!(restored["coordinator_revision"].as_i64(), Some(2));
    assert_eq!(restored["replayed"].as_bool(), Some(false));
    assert_eq!(
        lifecycle_row(server, channel_id),
        ("open".to_owned(), None, None, Some(1), 2)
    );
    assert_eq!(channel_state(server, channel_id), ("open".to_owned(), 3));
    // The holder is cleared to vacant with revision + 1 and no new lease.
    assert_eq!(coordinator_row(server, channel_id), (None, 2));
    assert_eq!(lease_states(server, channel_id), vec!["ended".to_owned()]);
    assert!(count(server, "notice_receipts", channel_id) > notices_before);

    // The pending invitation was revoked and no longer redeems.
    let (status, refused) = post(
        server.address,
        "/v1/invitations/redeem",
        &json!({"invite_id": world.pending_invite_id, "secret": world.pending_secret}),
        Some(&world.admin_token),
    );
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invite_not_found"));

    let (status, detail) = get(
        server.address,
        &format!("/v1/channels/{channel_id}"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["phase"].as_str(), Some("open"));
    assert_eq!(detail["generation"].as_i64(), Some(3));
    assert_eq!(detail["archived_at"], Value::Null);
    assert_eq!(detail["restore_deadline"], Value::Null);
    let (status, snapshot) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/snapshot"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{snapshot}");
    assert_eq!(snapshot["phase"].as_str(), Some("open"));
    assert_eq!(snapshot["generation"].as_i64(), Some(3));

    // A send carrying the old generation is stale; the new generation commits.
    let stale_message = uuid::Uuid::new_v4().to_string();
    let (status, refused) = publish(
        server,
        &world.member_token,
        channel_id,
        &question_body(
            &stale_message,
            &uuid::Uuid::new_v4().to_string(),
            2,
            &world.member_session,
            "infra",
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_generation"));
    // The archive ended every session, so the agent starts a new one.
    let session = create_session(server, &world.member_token, channel_id, &world.member_agent);
    let (status, published) = publish(
        server,
        &world.member_token,
        channel_id,
        &question_body(
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
            3,
            &session,
            "infra",
        ),
    );
    assert_eq!(status, 201, "{published}");

    // A byte-identical archive replay settles from the account-keyed receipt
    // and appends no event, even after the channel was restored.
    let archived_events = event_count(server, channel_id, "channel_archived");
    let (status, replayed) = archive(
        server,
        &world.admin_token,
        channel_id,
        &archive_operation,
        &ticket,
        &confirm,
    );
    assert_eq!(status, 200, "{replayed}");
    assert_eq!(replayed["replayed"].as_bool(), Some(true));
    assert_eq!(replayed["state"].as_str(), Some("archived"));
    assert_eq!(replayed["generation"].as_i64(), Some(2));
    assert_eq!(
        event_count(server, channel_id, "channel_archived"),
        archived_events
    );

    let (status, replayed) = restore(
        server,
        &world.admin_token,
        channel_id,
        &operation,
        &restore_ticket,
        &restore_confirm,
    );
    assert_eq!(status, 200, "{replayed}");
    assert_eq!(replayed["replayed"].as_bool(), Some(true));
    assert_eq!(replayed["generation"].as_i64(), Some(3));
    assert_eq!(event_count(server, channel_id, "channel_restored"), 1);

    // The other channel is untouched.
    let (status, detail) = get(
        server.address,
        &format!("/v1/channels/{}", world.other_channel_id),
        Some(&world.admin_token),
    );
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["phase"].as_str(), Some("open"));
    assert_eq!(detail["generation"].as_i64(), Some(1));
}

#[test]
fn archiving_needs_an_approval_for_exactly_that_action() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let token = &world.admin_token;

    // Looking needs no approval.
    let (status, previewed) = preview(server, token, channel_id, "archive", json!({}));
    assert_eq!(status, 200, "{previewed}");
    let ticket = previewed["ticket_id"].as_str().expect("ticket");
    let confirm = previewed["phrase"].as_str().expect("phrase");
    let path = format!("/v1/admin/channels/{channel_id}/archive");
    let body = |operation: &str| json!({"operation_id": operation, "ticket_id": ticket, "confirm": confirm});
    let operation = uuid::Uuid::new_v4().to_string();

    // A wrong phrase is refused as before and never asks anyone to approve it.
    let (status, refused) = post_once(
        server.address,
        &path,
        &json!({"operation_id": operation, "ticket_id": ticket, "confirm": "ARCHIVE"}),
        Some(token),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("confirmation_required")
    );

    // A saved credential alone cannot archive, however often it asks.
    let (status, refused) = post_once(server.address, &path, &body(&operation), Some(token));
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("approval_required"));
    let approval = refused["approval_id"].as_str().expect("approval");
    let (status, again) = post_once(server.address, &path, &body(&operation), Some(token));
    assert_eq!(status, 403, "{again}");
    assert_eq!(again["approval_id"].as_str(), Some(approval));
    assert_eq!(channel_state(server, channel_id), ("open".to_owned(), 1));

    approve(server.address, approval);
    let (status, archived) = post_once(server.address, &path, &body(&operation), Some(token));
    assert_eq!(status, 200, "{archived}");
    assert_eq!(channel_state(server, channel_id).0, "archived");

    // The approval was spent: the other channel needs its own.
    let other = &world.other_channel_id;
    let (status, previewed) = preview(server, token, other, "archive", json!({}));
    assert_eq!(status, 200, "{previewed}");
    let (status, refused) = post_once(
        server.address,
        &format!("/v1/admin/channels/{other}/archive"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": previewed["ticket_id"],
            "confirm": previewed["phrase"],
        }),
        Some(token),
    );
    assert_eq!(status, 403, "{refused}");
    assert_ne!(refused["approval_id"].as_str(), Some(approval));
    assert_eq!(channel_state(server, other).0, "open");
}

#[test]
fn lifecycle_status_reports_the_coordinator_and_last_audit() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let (status, requested) = request_role(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        0,
    );
    assert_eq!(status, 201, "{requested}");

    let (status, body) = lifecycle_status(server, &world.admin_token, channel_id);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(body["channel"].as_str(), Some("pilot"));
    assert_eq!(body["phase"].as_str(), Some("open"));
    assert_eq!(body["generation"].as_i64(), Some(1));
    assert_eq!(body["preview_revision"].as_i64(), Some(0));
    assert_eq!(body["archived_generation"], Value::Null);
    assert_eq!(
        body["coordinator"]["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(body["coordinator"]["revision"].as_i64(), Some(1));
    assert!(
        body["devices"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    );
    assert_eq!(body["last_audit"], Value::Null);

    // A member cannot read the control-plane status.
    let (status, refused) = lifecycle_status(server, &world.member_token, channel_id);
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));

    let (status, previewed) = preview(server, &world.admin_token, channel_id, "archive", json!({}));
    assert_eq!(status, 200, "{previewed}");
    let (status, body) = lifecycle_status(server, &world.admin_token, channel_id);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["preview_revision"].as_i64(), Some(1));
    assert_eq!(body["last_audit"]["action"].as_str(), Some("preview"));
    assert_eq!(body["last_audit"]["preview_revision"].as_i64(), Some(1));
    assert_eq!(body["last_audit"]["generation"].as_i64(), Some(1));
}

#[test]
fn no_local_migration_is_added_for_lifecycle() {
    let world = world();
    let connection = rusqlite::Connection::open(world.server.database()).expect("database");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version");
    assert_eq!(version, 19, "a new server migration must update this check");
    for table in [
        "channel_lifecycle",
        "lifecycle_tickets",
        "lifecycle_audit",
        "purge_jobs",
        "purge_inventory",
        "purge_approvals",
        "channel_tombstones",
    ] {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .expect("table lookup");
        assert!(exists, "{table} must exist on the server");
    }
    let authenticated_at: i64 = connection
        .query_row(
            "SELECT count(*) FROM pragma_table_info('refresh_credentials')
             WHERE name = 'authenticated_at'",
            [],
            |row| row.get(0),
        )
        .expect("column");
    assert_eq!(authenticated_at, 1);
}
