//! F-025 real-binary WebSocket hint acceptance tests.
//!
//! Synthetic accounts, devices and one-use invites only. The real
//! `postquay serve` binary is used; no real provider, keyring or user data is
//! involved.

mod support;

use serde_json::{Value, json};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use support::server::{
    OrganisationSeed, TestServer, config_text_with_access_ttl, invite, post, private_tempdir,
    wait_until_ready,
};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::Message;
use tungstenite::protocol::frame::{
    Frame,
    coding::{Data, OpCode},
};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, WebSocket};

const ORG_A: &str = "33333333-3333-4333-8333-333333333333";
const ORG_B: &str = "44444444-4444-4444-8444-444444444444";

fn start() -> TestServer {
    start_with_ttl(900)
}

fn start_with_ttl(access_token_ttl_seconds: u64) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG_A,
            name: "Synthetic A",
            admin: "subject-a",
        },
        OrganisationSeed {
            id: ORG_B,
            name: "Synthetic B",
            admin: "subject-b",
        },
    ];
    std::fs::write(
        &config,
        config_text_with_access_ttl(
            directory.path(),
            "127.0.0.1:0",
            &seeds,
            access_token_ttl_seconds,
        ),
    )
    .expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange(server: &TestServer, subject: &str, organisation: &str) -> Value {
    let body = json!({
        "invite": invite(server.address, subject, organisation),"device": {"hostname_label": "host-synthetic", "platform": "linux"},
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

fn refresh(value: &Value) -> String {
    value["refresh_secret"]
        .as_str()
        .expect("refresh secret")
        .to_owned()
}

fn device_id(value: &Value) -> String {
    value["device"]["device_id"]
        .as_str()
        .expect("device id")
        .to_owned()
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

fn create_session(server: &TestServer, token: &str, channel_id: &str, agent_id: &str) -> String {
    let (status, session) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
        Some(token),
    );
    assert_eq!(status, 201, "{session}");
    session["session_id"]
        .as_str()
        .expect("session id")
        .to_owned()
}

fn publish_question(server: &TestServer, token: &str, channel_id: &str, session_id: &str) -> Value {
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session_id,
            "kind": "question",
            "subject": "deploy",
            "body": "synthetic body",
        }),
        Some(token),
    );
    assert_eq!(status, 201, "publish failed: {body}");
    body
}

fn connect(
    server: &TestServer,
    token: Option<&str>,
) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, WsError> {
    let url = format!("ws://{}/v1/events", server.address);
    let mut request = url.into_client_request().expect("client request");
    if let Some(token) = token {
        request.headers_mut().insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {token}")).expect("header"),
        );
    }
    tungstenite::connect(request).map(|(socket, _)| socket)
}

fn read_json(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Value {
    let message = socket.read().expect("read a frame");
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).expect("json frame"),
        other => panic!("expected a text frame, got {other:?}"),
    }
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

fn close_code(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Option<u16> {
    loop {
        match socket.read() {
            Ok(Message::Close(frame)) => return frame.map(|frame| u16::from(frame.code)),
            Ok(Message::Text(text)) => panic!("nothing more may be told: {text}"),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

/// Read until the server closes. It must not tell anything more. Returns `None`
/// when the socket produced no close frame before the deadline.
fn wait_for_close(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    timeout: Duration,
) -> Option<u16> {
    let deadline = Instant::now() + timeout;
    loop {
        match socket.read() {
            Ok(Message::Close(frame)) => return frame.map(|frame| u16::from(frame.code)),
            Ok(Message::Text(text)) => panic!("nothing more may be told: {text}"),
            Ok(_) => {}
            Err(WsError::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                if Instant::now() >= deadline {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

#[test]
fn an_unauthenticated_upgrade_is_refused() {
    let server = start();
    match connect(&server, None) {
        Err(WsError::Http(response)) => {
            assert_eq!(response.status().as_u16(), 401);
        }
        other => panic!("expected a 401 handshake refusal, got {other:?}"),
    }
    let _ = server.stop_gracefully();
}

/// Nothing a client sends here is kept, so it cannot fill the server's memory.
#[test]
fn a_client_that_sends_data_is_disconnected() {
    let server = start();
    let token = access(&exchange(&server, "subject-a", ORG_A));
    let open = || {
        let mut socket = connect(&server, Some(&token)).expect("connect");
        set_read_timeout(&mut socket, Duration::from_secs(10));
        assert_eq!(read_json(&mut socket)["type"].as_str(), Some("ready"));
        socket
    };
    let ended = |socket: &mut WebSocket<MaybeTlsStream<TcpStream>>| loop {
        match socket.read() {
            Ok(Message::Close(_)) => return true,
            Ok(_) => {}
            Err(WsError::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return false;
            }
            Err(_) => return true,
        }
    };
    let mut asks = open();
    asks.send(Message::Ping(Default::default())).expect("ping");
    assert!(matches!(asks.read(), Ok(Message::Pong(_))));
    asks.send(Message::Text("synthetic".into())).expect("send");
    assert!(ended(&mut asks));

    // The start of a message that never ends.
    let mut fills = open();
    let part = Frame::message(vec![b'x'; 8 * 1024], OpCode::Data(Data::Text), false);
    let _ = fills.send(Message::Frame(part));
    assert!(ended(&mut fills));
    let _ = server.stop_gracefully();
}

#[test]
fn ready_then_content_free_hints_then_a_lapsed_grant_closes_with_1008() {
    let server = start();

    // Two devices for the same account: one observes the stream, the other
    // publishes. The observer's grant is then revoked.
    let observer = exchange(&server, "subject-a", ORG_A);
    let observer_token = access(&observer);
    let observer_device = device_id(&observer);
    let publisher = exchange(&server, "subject-a", ORG_A);
    let publisher_token = access(&publisher);

    let channel = create_channel(&server, &publisher_token);
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    let session_id = create_session(&server, &publisher_token, channel_id, agent_id);

    let mut socket = connect(&server, Some(&observer_token)).expect("authenticated upgrade");

    let ready = read_json(&mut socket);
    assert_eq!(ready["type"].as_str(), Some("ready"));
    let channels = ready["channels"].as_array().expect("ready channels");
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0]["channel_id"].as_str(), Some(channel_id));
    assert!(
        channels[0]["head_seq"]
            .as_i64()
            .is_some_and(|head| head >= 0)
    );

    let published = publish_question(&server, &publisher_token, channel_id, &session_id);
    let seq = published["seq"].as_i64().expect("seq");
    let hint = read_json(&mut socket);
    assert_eq!(hint["type"].as_str(), Some("hint"));
    assert_eq!(hint["channel_id"].as_str(), Some(channel_id));
    assert_eq!(hint["head_seq"].as_i64(), Some(seq));
    assert!(hint["generation"].as_i64().is_some());
    let text = hint.to_string();
    for forbidden in ["body", "subject", "token", "synthetic body"] {
        assert!(!text.contains(forbidden), "hint leaked {forbidden}: {text}");
    }

    // Revoke the observer's device through the admin route, then publish again
    // so the server rechecks and closes the lapsed socket with 1008.
    let (status, body) = post(
        server.address,
        &format!("/v1/admin/devices/{observer_device}/revoke"),
        &json!({}),
        Some(&publisher_token),
    );
    assert_eq!(status, 204, "revoke failed: {body}");
    publish_question(&server, &publisher_token, channel_id, &session_id);
    assert_eq!(close_code(&mut socket), Some(1008));

    let _ = server.stop_gracefully();
}

#[test]
fn an_expired_access_token_closes_the_socket_without_a_hint() {
    // A short access lifetime is injected through the server configuration,
    // not an environment hook (ruling R1).
    let server = start_with_ttl(3);
    let observer = exchange(&server, "subject-a", ORG_A);
    let mut socket = connect(&server, Some(&access(&observer))).expect("authenticated upgrade");
    let ready = read_json(&mut socket);
    assert_eq!(ready["type"].as_str(), Some("ready"));

    set_read_timeout(&mut socket, Duration::from_millis(500));
    assert_eq!(
        wait_for_close(&mut socket, Duration::from_secs(10)),
        Some(4001),
        "the socket must close at the access token's expiry with no hint, using the quiet-reconnect code"
    );

    let _ = server.stop_gracefully();
}

#[test]
fn a_logout_closes_the_socket_within_the_recheck_window_without_a_hint() {
    let server = start();
    let observer = exchange(&server, "subject-a", ORG_A);
    let mut socket = connect(&server, Some(&access(&observer))).expect("authenticated upgrade");
    let ready = read_json(&mut socket);
    assert_eq!(ready["type"].as_str(), Some("ready"));

    // Logout revokes the observer's access tokens for the organisation. No
    // message is published, so only the periodic recheck can close the socket.
    let (status, body) = post(
        server.address,
        "/v1/auth/logout",
        &json!({"refresh_secret": refresh(&observer)}),
        None,
    );
    assert_eq!(status, 200, "logout failed: {body}");

    set_read_timeout(&mut socket, Duration::from_millis(500));
    assert_eq!(
        wait_for_close(&mut socket, Duration::from_secs(40)),
        Some(1008),
        "a revoked access token must close within the recheck window"
    );

    let _ = server.stop_gracefully();
}

#[test]
fn an_organisation_b_credential_receives_no_hint_for_organisation_a() {
    let server = start();
    let a = exchange(&server, "subject-a", ORG_A);
    let a_token = access(&a);
    let b = exchange(&server, "subject-b", ORG_B);
    let b_token = access(&b);

    let channel = create_channel(&server, &a_token);
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    let session_id = create_session(&server, &a_token, channel_id, agent_id);

    let mut b_socket = connect(&server, Some(&b_token)).expect("B upgrade");
    let ready = read_json(&mut b_socket);
    assert_eq!(ready["channels"].as_array().expect("channels").len(), 0);

    publish_question(&server, &a_token, channel_id, &session_id);
    set_read_timeout(&mut b_socket, Duration::from_millis(750));
    match b_socket.read() {
        Err(WsError::Io(error))
            if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            // No hint crossed the tenant boundary.
        }
        other => panic!("organisation B received a frame: {other:?}"),
    }

    let _ = server.stop_gracefully();
}

/// The first conversation after joining is the one people notice most. An open
/// socket must learn about its new channel at once, not at its next recheck.
#[test]
fn a_channel_joined_while_connected_gets_hints_at_once() {
    let server = start();
    let token = access(&exchange(&server, "subject-1", ORG_A));
    let mut socket = connect(&server, Some(&token)).expect("connect");
    let ready = read_json(&mut socket);
    assert_eq!(ready["channels"].as_array().map(Vec::len), Some(0));

    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"].as_str().expect("channel");
    set_read_timeout(&mut socket, Duration::from_secs(5));
    assert_eq!(
        read_json(&mut socket)["channel_id"].as_str(),
        Some(channel_id)
    );
    let agent_id = channel["agent_id"].as_str().expect("agent");
    let session = create_session(&server, &token, channel_id, agent_id);
    let sent = publish_question(&server, &token, channel_id, &session);
    let hint = loop {
        let hint = read_json(&mut socket);
        if hint["head_seq"] == sent["seq"] {
            break hint;
        }
    };
    assert_eq!(hint["channel_id"].as_str(), Some(channel_id));

    // A new name is used by everybody who writes to the agent.
    let admin = access(&exchange(&server, "subject-a", ORG_A));
    let (status, renamed) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/agents/{agent_id}/rename"),
        &json!({"operation_id": uuid::Uuid::new_v4().to_string(), "name": "ops"}),
        Some(&admin),
    );
    assert_eq!(status, 200, "{renamed}");
    let hint = read_json(&mut socket);
    assert!(hint["head_seq"].as_i64() > sent["seq"].as_i64(), "{hint}");
}

/// A stopping server says so, so that a client connects again instead of
/// waiting for a connection that is gone.
/// How often the server process has the main database file open.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_databases(pid: u32) -> usize {
    #[cfg(target_os = "linux")]
    let files: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("open files")
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    #[cfg(target_os = "macos")]
    let files: Vec<String> = {
        let output = std::process::Command::new("/usr/sbin/lsof")
            .args(["-n", "-P", "-F", "n", "-p", &pid.to_string()])
            .output()
            .expect("lsof");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let databases = files.iter().filter(|name| name.ends_with(".sqlite3"));
    databases.count()
}

/// Each open database file costs a few descriptors, and there may be a hundred
/// quiet sockets for every person.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn quiet_sockets_keep_no_database_open() {
    let server = start();
    let token = access(&exchange(&server, "subject-a", ORG_A));
    let mut sockets: Vec<_> = (0..40)
        .map(|_| connect(&server, Some(&token)).expect("connect"))
        .collect();
    for socket in &mut sockets {
        assert_eq!(read_json(socket)["type"], "ready");
    }
    let open = open_databases(server.pid());
    // The writer, and at most eight idle readers.
    assert!((1..=12).contains(&open), "{open} for 40 sockets");
}

#[cfg(unix)]
#[test]
fn a_stopping_server_says_goodbye_to_open_sockets() {
    let server = start();
    let token = access(&exchange(&server, "subject-1", ORG_A));
    let mut socket = connect(&server, Some(&token)).expect("connect");
    read_json(&mut socket);
    let (status, stderr) = server.stop_gracefully();
    assert!(status.is_some_and(|status| status.success()), "{stderr}");
    set_read_timeout(&mut socket, Duration::from_secs(5));
    assert_eq!(close_code(&mut socket), Some(1012));
}
