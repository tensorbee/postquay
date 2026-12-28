//! F-034 optional channel coordinator integration tests.
//!
//! Synthetic accounts, devices and one-use invites only. No real
//! identity provider, channel or message is contacted. The real `postquay
//! serve` binary and a disposable temporary database are used.

mod support;

use serde_json::{Value, json};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::Duration;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, invite, post, private_tempdir, wait_until_ready,
};
use tungstenite::WebSocket;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::Message;
use tungstenite::stream::MaybeTlsStream;

const ORG: &str = "55555555-5555-4555-8555-555555555555";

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

fn coordination(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    action: Option<&str>,
    body: &Value,
) -> (u16, Value) {
    let path = match action {
        Some(action) => format!("/v1/channels/{channel_id}/coordination/{action}"),
        None => format!("/v1/channels/{channel_id}/coordination"),
    };
    match action {
        Some(_) => post(server.address, &path, body, Some(token)),
        None => get(server.address, &path, Some(token)),
    }
}

fn read_coordination(server: &TestServer, token: &str, channel_id: &str) -> Value {
    let (status, value) = coordination(server, token, channel_id, None, &json!({}));
    assert_eq!(status, 200, "{value}");
    value
}

fn request_role(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    session_id: &str,
    revision: i64,
) -> (u16, Value) {
    coordination(
        server,
        token,
        channel_id,
        Some("request"),
        &json!({
            "operation_id": operation_id,
            "session_id": session_id,
            "revision": revision,
        }),
    )
}

#[allow(clippy::too_many_arguments)]
fn release_role(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    session_id: &str,
    holder_agent_id: &str,
    revision: i64,
    lease_id: &str,
    fencing: i64,
) -> (u16, Value) {
    coordination(
        server,
        token,
        channel_id,
        Some("release"),
        &json!({
            "operation_id": operation_id,
            "session_id": session_id,
            "holder_agent_id": holder_agent_id,
            "revision": revision,
            "lease_id": lease_id,
            "fencing": fencing,
        }),
    )
}

fn grant_role(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    session_id: &str,
    target_agent_id: &str,
    revision: i64,
) -> (u16, Value) {
    coordination(
        server,
        token,
        channel_id,
        Some("grant"),
        &json!({
            "operation_id": operation_id,
            "session_id": session_id,
            "target_agent_id": target_agent_id,
            "revision": revision,
        }),
    )
}

fn policy(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    self_request: i64,
) -> (u16, Value) {
    coordination(
        server,
        token,
        channel_id,
        Some("policy"),
        &json!({"operation_id": operation_id, "self_request": self_request}),
    )
}

fn acquire_lease(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    session_id: &str,
    holder_agent_id: &str,
    revision: i64,
) -> (u16, Value) {
    coordination(
        server,
        token,
        channel_id,
        Some("lease"),
        &json!({
            "operation_id": operation_id,
            "session_id": session_id,
            "holder_agent_id": holder_agent_id,
            "revision": revision,
        }),
    )
}

fn acknowledge(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    event_id: &str,
    revision: i64,
    session_id: &str,
) -> (u16, Value) {
    coordination(
        server,
        token,
        channel_id,
        Some("acknowledge"),
        &json!({
            "operation_id": operation_id,
            "event_id": event_id,
            "revision": revision,
            "session_id": session_id,
        }),
    )
}

fn preview_transition(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    body: &Value,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions/preview"),
        body,
        Some(token),
    )
}

fn apply_transition(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    body: &Value,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions"),
        body,
        Some(token),
    )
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

fn coordinator_state(server: &TestServer, channel_id: &str) -> (Option<String>, i64, i64) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT holder_agent_id, revision, self_request FROM channel_coordinators
             WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("coordinator")
}

struct World {
    server: TestServer,
    admin_token: String,
    admin_agent: String,
    admin_session: String,
    member_token: String,
    member_token_b: String,
    member_agent: String,
    member_session: String,
    member_session_b: String,
    third_token: String,
    third_account: String,
    third_agent: String,
    third_session: String,
    channel_id: String,
}

fn world() -> World {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let admin_token = access(&admin);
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

    let (member_token, _member_account, member_agent) = join(
        &server,
        &admin_token,
        &channel_id,
        "subject-b",
        "builder",
        "host-b1",
    );
    let member_b = exchange(&server, "subject-b", "host-b2");
    let member_token_b = access(&member_b);
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);
    let member_session_b = create_session(&server, &member_token_b, &channel_id, &member_agent);

    let (third_token, third_account, third_agent) = join(
        &server,
        &admin_token,
        &channel_id,
        "subject-c",
        "reviewer",
        "host-c",
    );
    let third_session = create_session(&server, &third_token, &channel_id, &third_agent);

    World {
        server,
        admin_token,
        admin_agent,
        admin_session,
        member_token,
        member_token_b,
        member_agent,
        member_session,
        member_session_b,
        third_token,
        third_account,
        third_agent,
        third_session,
        channel_id,
    }
}

#[test]
fn two_simultaneous_requests_make_one_coordinator() {
    let world = world();
    let server = &world.server;
    let ready = std::sync::Barrier::new(2);
    let ask = |token: &str, session: &str| {
        let operation_id = uuid::Uuid::new_v4().to_string();
        ready.wait();
        request_role(server, token, &world.channel_id, &operation_id, session, 0)
    };
    let mut answers = std::thread::scope(|scope| {
        let member = scope.spawn(|| ask(&world.member_token, &world.member_session));
        let third = scope.spawn(|| ask(&world.third_token, &world.third_session));
        [member.join().expect("member"), third.join().expect("third")]
    });
    answers.sort_by_key(|(status, _)| *status);
    let [(won, winner), (status, refused)] = answers;
    assert_eq!(won, 201, "{winner}");
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("coordinator_held"));
    assert_eq!(refused["holder_agent_id"], winner["holder_agent_id"]);
    assert_eq!(count(server, "coordinator_leases", &world.channel_id), 1);
}

#[test]
fn race_release_grant_delayed_ack_policy_and_no_admin_access() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    let mut socket = connect(server, &world.admin_token);
    let ready = read_json(&mut socket);
    assert_eq!(ready["type"].as_str(), Some("ready"));

    // The member requests the vacant role first; the third agent presents the
    // same revision 0 and is refused with the winner's identity.
    let request_op = uuid::Uuid::new_v4().to_string();
    let (status, requested) = request_role(
        server,
        &world.member_token,
        channel_id,
        &request_op,
        &world.member_session,
        0,
    );
    assert_eq!(status, 201, "{requested}");
    assert_eq!(requested["revision"].as_i64(), Some(1));
    assert_eq!(
        requested["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(requested["lease"]["fencing"].as_i64(), Some(1));
    let lease_id = requested["lease"]["lease_id"]
        .as_str()
        .expect("lease id")
        .to_owned();
    let fencing = requested["lease"]["fencing"].as_i64().expect("fencing");

    let hint = read_json(&mut socket);
    assert_eq!(hint["type"].as_str(), Some("hint"));
    assert_eq!(hint["channel_id"].as_str(), Some(channel_id.as_str()));
    let head: i64 = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("head");
    assert_eq!(hint["head_seq"].as_i64(), Some(head));
    assert_no_frame(&mut socket);

    let (status, refused) = request_role(
        server,
        &world.third_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.third_session,
        0,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("coordinator_held"));
    assert_eq!(
        refused["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(refused["revision"].as_i64(), Some(1));

    assert_eq!(
        coordinator_state(server, channel_id),
        (Some(world.member_agent.clone()), 1, 1)
    );
    assert_eq!(count(server, "coordinator_leases", channel_id), 1);
    let changed_events: i64 = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT count(*) FROM events WHERE channel_id = ?1 AND kind = 'coordinator_changed'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("events");
    assert_eq!(changed_events, 1);

    // Every active member has exactly one receipt: the successor activation
    // and the others change. No free text is stored.
    assert_eq!(count(server, "notice_receipts", channel_id), 3);
    let notices: Vec<(String, String, i64)> = {
        let connection = rusqlite::Connection::open(server.database()).expect("database");
        let mut statement = connection
            .prepare(
                "SELECT recipient_agent_id, notice, revision FROM notice_receipts
                 WHERE channel_id = ?1 ORDER BY recipient_agent_id",
            )
            .expect("prepare");
        statement
            .query_map(rusqlite::params![channel_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    assert_eq!(
        notices
            .iter()
            .filter(|(_, notice, _)| notice == "activation")
            .count(),
        1
    );
    assert_eq!(
        notices
            .iter()
            .filter(|(_, notice, _)| notice == "change")
            .count(),
        2
    );
    assert!(
        notices
            .iter()
            .all(|(_, notice, _)| matches!(notice.as_str(), "activation" | "change"))
    );

    let view = read_coordination(server, &world.member_token, channel_id);
    assert_eq!(view["coordinator"]["revision"].as_i64(), Some(1));
    assert_eq!(
        view["coordinator"]["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(view["eligible_members"].as_array().map(Vec::len), Some(3));
    assert_eq!(view["lease"]["fencing"].as_i64(), Some(1));
    assert_eq!(view["permissions"]["can_release"].as_bool(), Some(true));
    assert_eq!(view["permissions"]["can_grant"].as_bool(), Some(false));
    assert_eq!(view["permissions"]["can_request"].as_bool(), Some(false));
    assert_eq!(view["pending_proposals"].as_array().map(Vec::len), Some(0));
    assert_eq!(view["duties"].as_array().map(Vec::len), Some(0));
    assert_eq!(view["permissions"]["can_offer"].as_bool(), Some(true));
    assert_eq!(view["permissions"]["can_accept"].as_bool(), Some(false));

    // One agent on two devices: the second device cannot present the lease.
    let (status, conflict) = acquire_lease(
        server,
        &world.member_token_b,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.member_session_b,
        &world.member_agent,
        1,
    );
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"].as_str(),
        Some("coordinator_lease_conflict")
    );
    let (status, conflict) = release_role(
        server,
        &world.member_token_b,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.member_session_b,
        &world.member_agent,
        1,
        &lease_id,
        fencing,
    );
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"].as_str(),
        Some("coordinator_lease_conflict")
    );

    // The acting device releases; the voluntary release acknowledges the
    // departing role's stand-down receipt.
    let release_op = uuid::Uuid::new_v4().to_string();
    let (status, released) = release_role(
        server,
        &world.member_token,
        channel_id,
        &release_op,
        &world.member_session,
        &world.member_agent,
        1,
        &lease_id,
        fencing,
    );
    assert_eq!(status, 200, "{released}");
    assert_eq!(released["revision"].as_i64(), Some(2));
    assert!(released["holder_agent_id"].is_null());
    let release_event = released["event_id"]
        .as_str()
        .expect("release event")
        .to_owned();
    let stand_down_ack: Option<String> = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT acknowledged_at FROM notice_receipts
             WHERE channel_id = ?1 AND event_id = ?2 AND recipient_agent_id = ?3",
            rusqlite::params![channel_id, release_event, world.member_agent],
            |row| row.get(0),
        )
        .expect("stand down");
    assert!(stand_down_ack.is_some());

    // Admin grants the vacant role to the third agent; the holder acquires a
    // lease through the lease route.
    let (status, granted) = grant_role(
        server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.admin_session,
        &world.third_agent,
        2,
    );
    assert_eq!(status, 201, "{granted}");
    assert_eq!(granted["revision"].as_i64(), Some(3));
    let (status, third_lease) = acquire_lease(
        server,
        &world.third_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.third_session,
        &world.third_agent,
        3,
    );
    assert_eq!(status, 200, "{third_lease}");
    let third_lease_id = third_lease["lease_id"]
        .as_str()
        .expect("lease id")
        .to_owned();
    let third_fencing = third_lease["fencing"].as_i64().expect("fencing");
    assert_eq!(third_fencing, 2, "fencing only increases");

    // A delayed acknowledgement of the revision-1 stand-down never removes
    // revision 3's holder.
    let (status, acknowledged) = acknowledge(
        server,
        &world.member_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &release_event,
        1,
        &world.member_session,
    );
    assert_eq!(status, 200, "{acknowledged}");
    assert_eq!(acknowledged["revision"].as_i64(), Some(1));
    assert_eq!(
        coordinator_state(server, channel_id),
        (Some(world.third_agent.clone()), 3, 1)
    );

    // Admin sets the vacant-role policy; the revision is unchanged and the
    // policy receipt is audited and readable by the admin's account.
    let policy_op = uuid::Uuid::new_v4().to_string();
    let (status, changed) = policy(server, &world.admin_token, channel_id, &policy_op, 0);
    assert_eq!(status, 200, "{changed}");
    assert_eq!(changed["self_request"].as_i64(), Some(0));
    assert_eq!(
        coordinator_state(server, channel_id),
        (Some(world.third_agent.clone()), 3, 0),
        "a policy change never advances the revision"
    );
    let (status, receipt) = get(
        server.address,
        &format!("/v1/operations/{policy_op}"),
        Some(&world.admin_token),
    );
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["kind"].as_str(), Some("policy"));
    assert_eq!(receipt["result"]["self_request"].as_i64(), Some(0));

    // The holder leaves; the role is vacant and the policy still refuses a
    // member's request before any write. Only an admin grant fills it.
    let (status, third_released) = release_role(
        server,
        &world.third_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.third_session,
        &world.third_agent,
        3,
        &third_lease_id,
        third_fencing,
    );
    assert_eq!(status, 200, "{third_released}");
    assert_eq!(third_released["revision"].as_i64(), Some(4));
    let (status, refused) = request_role(
        server,
        &world.member_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.member_session,
        4,
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("grant_required"));
    assert_eq!(
        coordinator_state(server, channel_id),
        (None, 4, 0),
        "the refused request writes nothing"
    );
    let (status, granted) = grant_role(
        server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.admin_session,
        &world.member_agent,
        4,
    );
    assert_eq!(status, 201, "{granted}");
    assert_eq!(granted["revision"].as_i64(), Some(5));
    assert_eq!(
        coordinator_state(server, channel_id),
        (Some(world.member_agent.clone()), 5, 0)
    );

    // Coordination grants no administrative access.
    let (status, denied) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({"intended_account_id": world.third_account, "agent_name": "extra"}),
        Some(&world.member_token),
    );
    assert_eq!(status, 403, "{denied}");
    assert_eq!(denied["error"]["code"].as_str(), Some("forbidden"));
    let (status, denied) = post(
        server.address,
        "/v1/admin/members",
        &json!({"role": "member", "kind": "human", "name": "subject-d"}),
        Some(&world.member_token),
    );
    assert_eq!(status, 403, "{denied}");
    assert_eq!(denied["error"]["code"].as_str(), Some("forbidden"));
    let (status, denied) = post(
        server.address,
        &format!(
            "/v1/channels/{channel_id}/agents/{}/rename",
            world.member_agent
        ),
        &json!({"name": "renamed", "operation_id": uuid::Uuid::new_v4().to_string()}),
        Some(&world.member_token),
    );
    assert_eq!(status, 403, "{denied}");
    let (status, denied) = post(
        server.address,
        &format!(
            "/v1/channels/{channel_id}/agents/{}/assign",
            world.member_agent
        ),
        &json!({"account_id": world.third_account, "operation_id": uuid::Uuid::new_v4().to_string()}),
        Some(&world.member_token),
    );
    assert_eq!(status, 403, "{denied}");

    // Another requester's resolution stays `not_requester`.
    let root = uuid::Uuid::new_v4().to_string();
    let (status, question) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": root,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": world.admin_session,
            "kind": "question",
            "recipient": "reviewer",
            "subject": "deploy",
            "body": "Synthetic question.",
        }),
        Some(&world.admin_token),
    );
    assert_eq!(status, 201, "{question}");
    let answer = uuid::Uuid::new_v4().to_string();
    let (status, answer_body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": answer,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": world.third_session,
            "kind": "answer",
            "reply_to": root,
            "body": "Synthetic answer.",
        }),
        Some(&world.third_token),
    );
    assert_eq!(status, 201, "{answer_body}");
    let (status, denied) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": world.member_session,
            "kind": "resolution",
            "reply_to": answer,
            "body": "Synthetic resolution.",
        }),
        Some(&world.member_token),
    );
    assert_eq!(status, 403, "{denied}");
    assert_eq!(denied["error"]["code"].as_str(), Some("not_requester"));

    let _ = world.server.stop_gracefully();
}

#[test]
fn non_members_and_requests_for_a_held_role_get_the_uniform_errors() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // An org member who is not in the channel sees the uniform 404.
    add_member(server, &world.admin_token, "subject-d");
    let outsider = exchange(server, "subject-d", "host-d");
    let outsider_token = access(&outsider);
    let (status, denied) = coordination(server, &outsider_token, channel_id, None, &json!({}));
    assert_eq!(status, 404, "{denied}");
    assert_eq!(denied["error"]["code"].as_str(), Some("not_found"));

    let (status, denied) = request_role(
        server,
        &outsider_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.member_session,
        0,
    );
    assert_eq!(status, 404, "{denied}");
    assert_eq!(denied["error"]["code"].as_str(), Some("not_found"));

    // Whoever asks for a role that is held is told so.
    let (status, requested) = request_role(
        server,
        &world.member_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.member_session,
        0,
    );
    assert_eq!(status, 201, "{requested}");
    let (status, denied) = request_role(
        server,
        &world.third_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.third_session,
        1,
    );
    assert_eq!(status, 409, "{denied}");
    assert_eq!(denied["error"]["code"].as_str(), Some("coordinator_held"));

    let _ = world.server.stop_gracefully();
}

#[test]
fn a_request_replay_returns_the_same_values_and_changed_content_conflicts() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    let operation = uuid::Uuid::new_v4().to_string();
    let (status, first) = request_role(
        server,
        &world.member_token,
        channel_id,
        &operation,
        &world.member_session,
        0,
    );
    assert_eq!(status, 201, "{first}");
    let (status, replay) = request_role(
        server,
        &world.member_token,
        channel_id,
        &operation,
        &world.member_session,
        0,
    );
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["replayed"].as_bool(), Some(true));
    assert_eq!(replay["revision"], first["revision"]);
    assert_eq!(replay["lease"], first["lease"]);
    assert_eq!(replay["event_id"], first["event_id"]);

    let (status, conflict) = request_role(
        server,
        &world.member_token,
        channel_id,
        &operation,
        &world.member_session,
        1,
    );
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"].as_str(),
        Some("operation_conflict")
    );
    assert_eq!(
        coordinator_state(server, channel_id),
        (Some(world.member_agent.clone()), 1, 1)
    );

    let _ = world.server.stop_gracefully();
}

#[test]
fn a_coordinator_only_transfer_updates_the_read_route_and_lease_fencing() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // The admin holds the role and acquires its lease.
    let (status, granted) = grant_role(
        server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.admin_session,
        &world.admin_agent,
        0,
    );
    assert_eq!(status, 201, "{granted}");
    let (status, leased) = acquire_lease(
        server,
        &world.admin_token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.admin_session,
        &world.admin_agent,
        1,
    );
    assert_eq!(status, 200, "{leased}");
    let fencing_before = leased["fencing"].as_i64().expect("fencing");

    // Offer the role only; a coordinator-only transfer needs no handover
    // reference and moves no work.
    let (status, previewed) = preview_transition(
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
    let (status, applied) = apply_transition(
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
        .expect("proposal id")
        .to_owned();

    let (status, accept_previewed) = preview_transition(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{accept_previewed}");
    let (status, committed) = apply_transition(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": accept_previewed["preview_id"],
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(committed["state"].as_str(), Some("committed"));

    // The read route shows the new holder and revision, no work assignments and
    // the successor's fresh lease with a higher fencing number.
    let view = read_coordination(server, &world.member_token, channel_id);
    assert_eq!(view["coordinator"]["revision"].as_i64(), Some(2));
    assert_eq!(
        view["coordinator"]["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert!(
        view["lease"]["fencing"].as_i64().unwrap_or(0) > fencing_before,
        "the new lease fencing must be higher: {view}"
    );
    assert_eq!(view["pending_proposals"].as_array().map(Vec::len), Some(0));
    assert_eq!(view["assignments"].as_array().map(Vec::len), Some(0));

    // The old role lease is ended and exactly one lease is active.
    let leases = role_leases(server, channel_id);
    assert_eq!(
        leases.iter().filter(|row| row.2 == "active").count(),
        1,
        "one active role lease: {leases:?}"
    );
    assert!(
        leases
            .iter()
            .any(|row| row.1 == world.admin_agent && row.2 == "ended"),
        "the old holder's lease is ended: {leases:?}"
    );
    let active = leases
        .iter()
        .find(|row| row.2 == "active")
        .expect("active lease");
    assert_eq!(active.1, world.member_agent);
    assert!(active.3 > fencing_before);
}
