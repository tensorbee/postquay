//! F-037 leave, revoke and hand over integration tests.
//!
//! Synthetic accounts, devices, one-use invites and a disposable
//! temporary database only. No real identity provider, channel, message or
//! credential is contacted. The real `postquay serve` binary is used.
//!
//! The acceptance is "Leave with and without a successor. Preserve held drafts.
//! A detached client cannot resume a revoked role or remove another member."
//! Held drafts and spool copies are covered by `tests/leave.rs` at the daemon
//! boundary; this file proves the server transaction, consent and role rules.

mod support;

use serde_json::{Value, json};
use support::server::{
    OrganisationSeed, TestServer, config_text, delete, get, invite, post, private_tempdir,
    wait_until_ready,
};

const ORG: &str = "88888888-8888-4888-8888-888888888888";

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
            "body": "Can you deploy?",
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
            "subject": "handover",
            "body": "Objective, checks and next step.",
        }),
    );
    assert_eq!(status, 201, "{body}");
    message_id
}

fn preview(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions/preview"),
        body,
        Some(token),
    )
}

fn apply(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions"),
        body,
        Some(token),
    )
}

fn create_duty(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    name: &str,
    holder: &str,
) -> String {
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
    body["duty_id"].as_str().expect("duty id").to_owned()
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

fn event_count(server: &TestServer, kind: &str, channel_id: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT count(*) FROM events WHERE channel_id = ?1 AND kind = ?2",
            rusqlite::params![channel_id, kind],
            |row| row.get(0),
        )
        .expect("event count")
}

fn receipt_count(server: &TestServer, channel_id: &str, kind: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT count(*) FROM mutation_receipts WHERE channel_id = ?1 AND kind = ?2",
            rusqlite::params![channel_id, kind],
            |row| row.get(0),
        )
        .expect("receipt count")
}

fn count(server: &TestServer, table: &str, channel_id: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            &format!("SELECT count(*) FROM {table} WHERE channel_id = ?1"),
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("count")
}

fn work_row(server: &TestServer, channel_id: &str, work_id: &str) -> (Option<String>, i64) {
    let connection = support::server::open_db(server.database());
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
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT holder_agent_id, revision FROM named_duties
             WHERE channel_id = ?1 AND duty_id = ?2",
            rusqlite::params![channel_id, duty_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("duty row")
}

fn coordinator_row(server: &TestServer, channel_id: &str) -> (Option<String>, i64) {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT holder_agent_id, revision FROM channel_coordinators
             WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("coordinator row")
}

fn role_leases(server: &TestServer, channel_id: &str) -> Vec<(String, String, String, i64)> {
    let connection = support::server::open_db(server.database());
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

fn claim_states(server: &TestServer, channel_id: &str, message_id: &str) -> Vec<String> {
    let connection = support::server::open_db(server.database());
    let mut statement = connection
        .prepare(
            "SELECT state FROM claims
             WHERE channel_id = ?1 AND message_id = ?2 ORDER BY granted_at, lease_id",
        )
        .expect("prepare");
    statement
        .query_map(rusqlite::params![channel_id, message_id], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn agent_state(server: &TestServer, channel_id: &str, agent_id: &str) -> (String, Option<String>) {
    let connection = support::server::open_db(server.database());
    let state: String = connection
        .query_row(
            "SELECT state FROM channel_agents WHERE channel_id = ?1 AND agent_id = ?2",
            rusqlite::params![channel_id, agent_id],
            |row| row.get(0),
        )
        .expect("agent state");
    let retired_at: Option<String> = connection
        .query_row(
            "SELECT retired_at FROM channel_agent_names
             WHERE channel_id = ?1 AND agent_id = ?2",
            rusqlite::params![channel_id, agent_id],
            |row| row.get(0),
        )
        .expect("name retired");
    (state, retired_at)
}

fn membership_state(server: &TestServer, channel_id: &str, agent_id: &str) -> String {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT state FROM channel_memberships WHERE channel_id = ?1 AND agent_id = ?2",
            rusqlite::params![channel_id, agent_id],
            |row| row.get(0),
        )
        .expect("membership state")
}

fn open_sessions(server: &TestServer, channel_id: &str, agent_id: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT count(*) FROM agent_sessions
             WHERE channel_id = ?1 AND agent_id = ?2 AND ended_at IS NULL",
            rusqlite::params![channel_id, agent_id],
            |row| row.get(0),
        )
        .expect("session count")
}

fn channel_state(server: &TestServer, channel_id: &str) -> (String, i64, i64) {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT state, generation, head_seq FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("channel state")
}

struct World {
    server: TestServer,
    admin_token: String,
    admin_agent: String,
    admin_session: String,
    member_token: String,
    member_agent: String,
    member_session: String,
    third_token: String,
    third_agent: String,
    third_session: String,
    channel_id: String,
}

fn world() -> World {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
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

    let (member_token, _member_account, member_agent) = join(
        &server,
        &admin_token,
        &channel_id,
        "subject-b",
        "builder",
        "host-b",
    );
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);
    let (third_token, _third_account, third_agent) = join(
        &server,
        &admin_token,
        &channel_id,
        "subject-c",
        "reviewer",
        "host-c",
    );
    let third_session = create_session(&server, &third_token, &channel_id, &third_agent);

    let (status, granted) = grant_role(
        &server,
        &admin_token,
        &channel_id,
        &admin_session,
        &admin_agent,
        0,
    );
    assert_eq!(status, 201, "{granted}");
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
        admin_agent,
        admin_session,
        member_token,
        member_agent,
        member_session,
        third_token,
        third_agent,
        third_session,
        channel_id,
    }
}

/// A successor's request for the departing agent's work, duty and optionally
/// the role, with a committed handover reference. The request is pending with
/// the incoming side (the successor) already approved.
fn request_proposal(
    world: &World,
    work_id: &str,
    duty_id: &str,
    include_coordinator: bool,
    handover: &str,
) -> String {
    let (status, previewed) = preview(
        &world.server,
        &world.member_token,
        &world.channel_id,
        &json!({
            "action": "request",
            "session_id": world.member_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "duty_ids": [duty_id],
            "include_coordinator": include_coordinator,
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let (status, applied) = apply(
        &world.server,
        &world.member_token,
        &world.channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": previewed["preview_id"],
            "action": "request",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    applied["proposal_id"]
        .as_str()
        .expect("proposal id")
        .to_owned()
}

fn leave_preview_body(session_id: &str, successor: Option<&str>, proposal: Option<&str>) -> Value {
    let mut body = json!({
        "action": "leave",
        "session_id": session_id,
    });
    if let Some(successor) = successor {
        body["successor_agent_id"] = json!(successor);
    }
    if let Some(proposal) = proposal {
        body["proposal_id"] = json!(proposal);
    }
    body
}

#[test]
fn leave_without_a_successor_returns_everything_to_unassigned() {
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
    let duty_id = create_duty(
        server,
        &world.admin_token,
        channel_id,
        "build lead",
        &world.admin_agent,
    );
    let (status, claimed) = claim(
        server,
        &world.admin_token,
        channel_id,
        &work_id,
        &world.admin_session,
    );
    assert_eq!(status, 201, "{claimed}");
    status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let before = channel_state(server, channel_id);
    let leases_before = role_leases(server, channel_id);

    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(&world.admin_session, None, None),
    );
    assert_eq!(status, 200, "{previewed}");
    assert_eq!(previewed["action"].as_str(), Some("leave"));
    assert_eq!(
        previewed["agent_id"].as_str(),
        Some(world.admin_agent.as_str())
    );
    assert_eq!(previewed["impact"]["work_count"].as_i64(), Some(1));
    assert_eq!(previewed["impact"]["duty_count"].as_i64(), Some(1));
    assert_eq!(previewed["impact"]["coordinator"].as_bool(), Some(true));
    assert_eq!(
        previewed["coordinator"]["disposition"].as_str(),
        Some("vacant")
    );
    assert_eq!(
        previewed["will_be_unassigned"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(
        previewed["required_approvals"].as_array().map(Vec::len),
        Some(0)
    );

    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (status, left) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "action": "leave",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 200, "{left}");
    assert_eq!(left["state"].as_str(), Some("left"));
    assert_eq!(left["agent_id"].as_str(), Some(world.admin_agent.as_str()));
    assert!(left["successor_agent_id"].is_null());
    assert_eq!(left["coordinator_disposition"].as_str(), Some("vacant"));
    assert!(left["event_id"].as_str().is_some());

    assert_eq!(work_row(server, channel_id, &work_id), (None, 2));
    assert_eq!(duty_row(server, channel_id, &duty_id), (None, 2));
    assert_eq!(coordinator_row(server, channel_id), (None, 2));
    assert_eq!(claim_states(server, channel_id, &work_id), vec!["revoked"]);
    assert_eq!(open_sessions(server, channel_id, &world.admin_agent), 0);
    assert_eq!(
        agent_state(server, channel_id, &world.admin_agent).0,
        "retired"
    );
    assert!(
        agent_state(server, channel_id, &world.admin_agent)
            .1
            .is_some()
    );
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "revoked"
    );
    let after_leases = role_leases(server, channel_id);
    assert!(
        after_leases
            .iter()
            .all(|(_, _, state, _)| state != "active"),
        "a departed holder keeps no active role lease: {after_leases:?}"
    );
    assert_eq!(after_leases.len(), leases_before.len());

    assert_eq!(event_count(server, "member_left", channel_id), 1);
    assert_eq!(event_count(server, "work_transferred", channel_id), 1);
    assert_eq!(event_count(server, "coordinator_changed", channel_id), 2);
    assert_eq!(receipt_count(server, channel_id, "leave"), 1);

    let after = channel_state(server, channel_id);
    assert_eq!(after.0, "open");
    assert_eq!(after.1, before.1);
    assert!(after.2 > before.2);
    // The remaining members are untouched.
    assert_eq!(
        membership_state(server, channel_id, &world.member_agent),
        "active"
    );
    assert_eq!(
        membership_state(server, channel_id, &world.third_agent),
        "active"
    );
    // What was written to and by the one that left keeps its name.
    let path = format!("/v1/channels/{channel_id}");
    for page in ["events", "snapshot"] {
        let (status, body) = get(
            server.address,
            &format!("{path}/{page}?after_seq=0"),
            Some(&world.member_token),
        );
        assert_eq!(status, 200, "{body}");
        let messages = body[page]
            .as_array()
            .or(body["messages"].as_array())
            .expect("messages");
        let of = |kind: &str| {
            messages
                .iter()
                .map(|item| {
                    if item["message"].is_object() {
                        &item["message"]
                    } else {
                        item
                    }
                })
                .find(|message| message["kind"] == kind)
                .unwrap_or_else(|| panic!("no {kind} in {body}"))
        };
        assert_eq!(of("status")["sender"], "infra", "{page}");
        assert_eq!(of("question")["recipient"], "infra", "{page}");
    }
}

#[test]
fn leave_with_a_consenting_request_moves_work_duty_and_role() {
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
    let duty_id = create_duty(
        server,
        &world.admin_token,
        channel_id,
        "build lead",
        &world.admin_agent,
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let proposal_id = request_proposal(&world, &work_id, &duty_id, true, &handover);

    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(
            &world.admin_session,
            Some(&world.member_agent),
            Some(&proposal_id),
        ),
    );
    assert_eq!(status, 200, "{previewed}");
    assert_eq!(
        previewed["proposal_id"].as_str(),
        Some(proposal_id.as_str())
    );
    assert_eq!(
        previewed["coordinator"]["disposition"].as_str(),
        Some("transfer")
    );
    assert_eq!(
        previewed["coordinator"]["successor_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert!(
        previewed["will_be_unassigned"]
            .as_array()
            .expect("unassigned")
            .is_empty()
    );

    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (status, left) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "action": "leave",
            "session_id": world.admin_session,
            "proposal_id": proposal_id,
            "successor_agent_id": world.member_agent,
        }),
    );
    assert_eq!(status, 200, "{left}");
    assert_eq!(left["state"].as_str(), Some("left"));
    assert_eq!(
        left["successor_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(left["coordinator_disposition"].as_str(), Some("transfer"));

    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(
        duty_row(server, channel_id, &duty_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(
        coordinator_row(server, channel_id),
        (Some(world.member_agent.clone()), 2)
    );
    // The consenting successor gets a fresh role lease; the departed holder's
    // lease is ended.
    let leases = role_leases(server, channel_id);
    assert!(
        leases
            .iter()
            .any(|(_, holder, state, _)| holder == &world.member_agent && state == "active"),
        "{leases:?}"
    );
    assert!(
        leases
            .iter()
            .filter(|(_, holder, _, _)| holder == &world.admin_agent)
            .all(|(_, _, state, _)| state != "active"),
        "{leases:?}"
    );
    // The departing agent was the channel admin; leave never transfers admin.
    assert_eq!(
        membership_state(server, channel_id, &world.member_agent),
        "active"
    );
    let connection = support::server::open_db(server.database());
    let member_role: String = connection
        .query_row(
            "SELECT role FROM channel_memberships WHERE channel_id = ?1 AND agent_id = ?2",
            rusqlite::params![channel_id, world.member_agent],
            |row| row.get(0),
        )
        .expect("member role");
    assert_eq!(member_role, "member");
    // The proposal is committed and the outgoing acceptance was recorded.
    let proposal_state: String = connection
        .query_row(
            "SELECT state FROM transfer_proposals WHERE channel_id = ?1 AND proposal_id = ?2",
            rusqlite::params![channel_id, proposal_id],
            |row| row.get(0),
        )
        .expect("proposal state");
    assert_eq!(proposal_state, "committed");
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "revoked"
    );
    assert_eq!(event_count(server, "member_left", channel_id), 1);
}

#[test]
fn leave_with_a_request_without_the_role_clears_the_role() {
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
    let duty_id = create_duty(
        server,
        &world.admin_token,
        channel_id,
        "build lead",
        &world.admin_agent,
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let proposal_id = request_proposal(&world, &work_id, &duty_id, false, &handover);

    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(
            &world.admin_session,
            Some(&world.member_agent),
            Some(&proposal_id),
        ),
    );
    assert_eq!(status, 200, "{previewed}");
    assert_eq!(
        previewed["coordinator"]["disposition"].as_str(),
        Some("vacant")
    );
    assert!(previewed["coordinator"]["successor_agent_id"].is_null());
    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (status, left) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "action": "leave",
            "session_id": world.admin_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{left}");
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(
        duty_row(server, channel_id, &duty_id),
        (Some(world.member_agent.clone()), 2)
    );
    assert_eq!(coordinator_row(server, channel_id), (None, 2));
    assert_eq!(left["coordinator_disposition"].as_str(), Some("vacant"));
}

#[test]
fn the_last_agent_can_leave_and_the_channel_stays_open() {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "solo", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"]
        .as_str()
        .expect("admin agent")
        .to_owned();
    let admin_session = create_session(&server, &admin_token, &channel_id, &admin_agent);
    let before = channel_state(&server, &channel_id);

    let (status, previewed) = preview(
        &server,
        &admin_token,
        &channel_id,
        &leave_preview_body(&admin_session, None, None),
    );
    assert_eq!(status, 200, "{previewed}");
    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (status, left) = apply(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "action": "leave",
            "session_id": admin_session,
        }),
    );
    assert_eq!(status, 200, "{left}");
    let after = channel_state(&server, &channel_id);
    assert_eq!(after.0, "open");
    assert_eq!(after.1, before.1);
    assert_eq!(count(&server, "channel_memberships", &channel_id), 1);
    assert_eq!(
        membership_state(&server, &channel_id, &admin_agent),
        "revoked"
    );
    assert_eq!(coordinator_row(&server, &channel_id), (None, 0));
    assert_eq!(event_count(&server, "member_left", &channel_id), 1);
    // The departed account no longer lists the channel.
    let (status, listed) = get(server.address, "/v1/channels", Some(&admin_token));
    assert_eq!(status, 200, "{listed}");
    assert!(
        !listed["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .any(|channel| channel["channel_id"].as_str() == Some(channel_id.as_str()))
    );
}

#[test]
fn a_closed_client_cannot_leave_or_lease_and_no_body_names_another_agent() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let (status, ended) = delete(
        server.address,
        &format!("/v1/sessions/{}", world.admin_session),
        Some(&world.admin_token),
    );
    assert_eq!(status, 200, "{ended}");

    let (status, refused) = acquire_role_lease(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        &world.admin_agent,
        1,
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("session_closed"));

    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(&world.admin_session, None, None),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("session_closed"));

    let (status, refused) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": uuid::Uuid::new_v4().to_string(),
            "action": "leave",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("session_closed"));

    // A body that names another agent is rejected, never honoured.
    let (status, refused) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "leave",
            "session_id": world.member_session,
            "agent_id": world.admin_agent,
        }),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_payload"));
    // The other member is untouched and the departed client did not remove it.
    assert_eq!(
        membership_state(server, channel_id, &world.member_agent),
        "active"
    );
    assert_eq!(
        membership_state(server, channel_id, &world.third_agent),
        "active"
    );
}

#[test]
fn an_unconsenting_successor_is_refused_and_the_role_stays() {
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
    // An offer has the outgoing side approved at creation but the successor has
    // not accepted the incoming side, so it is not consenting.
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
    let coordinator_before = coordinator_row(server, channel_id);
    let work_before = work_row(server, channel_id, &work_id);

    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(
            &world.admin_session,
            Some(&world.member_agent),
            Some(&proposal_id),
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("consent_required"));
    // The refusal writes nothing.
    assert_eq!(coordinator_row(server, channel_id), coordinator_before);
    assert_eq!(work_row(server, channel_id, &work_id), work_before);
    assert_eq!(event_count(server, "member_left", channel_id), 0);
}

#[test]
fn a_leave_naming_an_expired_proposal_marks_it_and_refuses_with_proposal_closed() {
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
    let duty_id = create_duty(
        server,
        &world.admin_token,
        channel_id,
        "release duty",
        &world.admin_agent,
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let proposal_id = request_proposal(&world, &work_id, &duty_id, false, &handover);
    {
        // A synthetic expiry, so the test never waits 24 hours.
        let connection = support::server::open_db(server.database());
        connection
            .execute(
                "UPDATE transfer_proposals SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE proposal_id = ?1",
                rusqlite::params![&proposal_id],
            )
            .expect("expire proposal");
    }
    let work_before = work_row(server, channel_id, &work_id);
    let duty_before = duty_row(server, channel_id, &duty_id);

    let (status, refused) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": uuid::Uuid::new_v4().to_string(),
            "action": "leave",
            "session_id": world.admin_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("proposal_closed"));
    assert_eq!(refused["reason"].as_str(), Some("expired"));

    // The expired pending proposal is marked in the leave transaction, with
    // one `proposal_closed` event and one receipt per party, and nothing moves.
    let state: String = {
        let connection = support::server::open_db(server.database());
        connection
            .query_row(
                "SELECT state FROM transfer_proposals WHERE proposal_id = ?1",
                rusqlite::params![&proposal_id],
                |row| row.get(0),
            )
            .expect("proposal state")
    };
    assert_eq!(state, "expired");
    assert_eq!(event_count(server, "proposal_closed", channel_id), 1);
    let receipts: i64 = {
        let connection = support::server::open_db(server.database());
        connection
            .query_row(
                "SELECT count(*) FROM notice_receipts r
                 JOIN events e ON e.event_id = r.event_id
                 WHERE r.channel_id = ?1 AND e.kind = 'proposal_closed'",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("receipt count")
    };
    assert_eq!(
        receipts, 2,
        "the target and the outgoing holder are notified"
    );
    assert_eq!(work_row(server, channel_id, &work_id), work_before);
    assert_eq!(duty_row(server, channel_id, &duty_id), duty_before);
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "active"
    );
    assert_eq!(event_count(server, "member_left", channel_id), 0);
}

#[test]
fn a_concurrent_revision_advance_refuses_the_leave() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    // Both other agents ask for this work, so a fourth one asked the question.
    let (asker_token, _, asker_agent) = join(
        server,
        &world.admin_token,
        channel_id,
        "subject-d",
        "asker",
        "host-d",
    );
    let asker_session = create_session(server, &asker_token, channel_id, &asker_agent);
    let work_id = question(server, &asker_token, channel_id, &asker_session, "infra");
    let duty_id = create_duty(
        server,
        &world.admin_token,
        channel_id,
        "build lead",
        &world.admin_agent,
    );
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let proposal_id = request_proposal(&world, &work_id, &duty_id, false, &handover);

    // Move the work to the third agent after the proposal recorded revision 1.
    let (status, offered) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "work_ids": [work_id],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{offered}");
    let (status, applied) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": offered["preview_id"],
            "action": "offer",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let moving = applied["proposal_id"]
        .as_str()
        .expect("moving proposal")
        .to_owned();
    let (status, accept_preview) = preview(
        server,
        &world.third_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.third_session,
            "proposal_id": moving,
        }),
    );
    assert_eq!(status, 200, "{accept_preview}");
    let (status, committed) = apply(
        server,
        &world.third_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": accept_preview["preview_id"],
            "action": "accept",
            "session_id": world.third_session,
            "proposal_id": moving,
        }),
    );
    assert_eq!(status, 200, "{committed}");
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.third_agent.clone()), 2)
    );

    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(
            &world.admin_session,
            Some(&world.member_agent),
            Some(&proposal_id),
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_revision"));
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "active"
    );
    assert_eq!(event_count(server, "member_left", channel_id), 0);
}

#[test]
fn an_uncertain_effect_refuses_the_leave() {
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
    let (status, claimed) = claim(
        server,
        &world.admin_token,
        channel_id,
        &work_id,
        &world.admin_session,
    );
    assert_eq!(status, 201, "{claimed}");
    let lease_id = claimed["lease_id"].as_str().expect("lease").to_owned();
    let fencing = claimed["fencing"].as_i64().expect("fencing");
    let effect_id = uuid::Uuid::new_v4().to_string();
    let (status, recorded) = record_effect(
        server,
        &world.admin_token,
        channel_id,
        &lease_id,
        &world.admin_session,
        fencing,
        &effect_id,
        "started",
    );
    assert_eq!(status, 201, "{recorded}");

    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(&world.admin_session, None, None),
    );
    assert_eq!(status, 200, "{previewed}");
    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (status, refused) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "action": "leave",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("effect_uncertain"));
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "active"
    );
    assert_eq!(event_count(server, "member_left", channel_id), 0);
}

#[test]
fn two_simultaneous_leaves_commit_once() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(&world.admin_session, None, None),
    );
    assert_eq!(status, 200, "{previewed}");
    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let first = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "preview_id": preview_id,
        "action": "leave",
        "session_id": world.admin_session,
    });
    let second = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "preview_id": preview_id,
        "action": "leave",
        "session_id": world.admin_session,
    });
    let ready = std::sync::Barrier::new(2);
    let ask = |body| {
        ready.wait();
        apply(server, &world.admin_token, channel_id, body)
    };
    let mut answers = std::thread::scope(|scope| {
        let (first, second) = (scope.spawn(|| ask(&first)), scope.spawn(|| ask(&second)));
        [first.join().expect("first"), second.join().expect("second")]
    });
    answers.sort_by_key(|(status, _)| *status);
    let [(left, answer), (status, refused)] = answers;
    assert_eq!(left, 200, "{answer}");
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("session_closed"));
    assert_eq!(event_count(server, "member_left", channel_id), 1);
}

#[test]
fn a_leave_preview_is_actor_bound_and_carries_an_expiry() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(&world.admin_session, None, None),
    );
    assert_eq!(status, 200, "{previewed}");
    let preview_id = previewed["preview_id"].as_str().expect("preview id");
    assert!(uuid::Uuid::parse_str(preview_id).is_ok());
    assert!(previewed["expires_at"].as_str().is_some());

    // The preview binds the departing session. Another agent's session cannot
    // consume it, and nothing moves.
    let (status, refused) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "action": "leave",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_revision"));
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "active"
    );
    assert_eq!(
        membership_state(server, channel_id, &world.member_agent),
        "active"
    );
    assert_eq!(event_count(server, "member_left", channel_id), 0);
}

#[test]
fn a_lost_leave_response_is_recovered_from_the_departure_receipt() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let (status, previewed) = preview(
        server,
        &world.admin_token,
        channel_id,
        &leave_preview_body(&world.admin_session, None, None),
    );
    assert_eq!(status, 200, "{previewed}");
    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let body = json!({
        "operation_id": operation_id,
        "preview_id": preview_id,
        "action": "leave",
        "session_id": world.admin_session,
    });
    let (status, left) = apply(server, &world.admin_token, channel_id, &body);
    assert_eq!(status, 200, "{left}");
    assert_eq!(left["state"].as_str(), Some("left"));
    let before = channel_state(server, channel_id);
    assert_eq!(event_count(server, "member_left", channel_id), 1);

    // The session ended with the departure. An identical retry is settled from
    // the account-keyed receipt before the session check, with no second event
    // or revision.
    let (status, replayed) = apply(server, &world.admin_token, channel_id, &body);
    assert_eq!(status, 200, "{replayed}");
    assert_eq!(replayed["state"].as_str(), Some("left"));
    assert_eq!(replayed["replayed"].as_bool(), Some(true));
    assert_eq!(replayed["event_id"], left["event_id"]);
    assert_eq!(
        replayed["revisions"]["coordinator"]["revision"].as_i64(),
        left["revisions"]["coordinator"]["revision"].as_i64()
    );
    assert_eq!(event_count(server, "member_left", channel_id), 1);
    assert_eq!(channel_state(server, channel_id), before);
    let (status, receipt) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&world.admin_token),
    );
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["kind"].as_str(), Some("leave"));
    let result = &receipt["result"];
    assert_eq!(result["state"].as_str(), Some("left"));
    assert_eq!(result["event_id"], left["event_id"]);
    assert_eq!(
        result["revisions"]["coordinator"]["revision"].as_i64(),
        left["revisions"]["coordinator"]["revision"].as_i64()
    );
    assert_eq!(
        result["agent_id"].as_str(),
        Some(world.admin_agent.as_str())
    );

    // Another account gets the uniform 404 and nothing else was written.
    let (status, _) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&world.member_token),
    );
    assert_eq!(status, 404);
    assert_eq!(event_count(server, "member_left", channel_id), 1);
    assert_eq!(channel_state(server, channel_id), before);
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "revoked"
    );
}

#[test]
fn no_server_migration_is_added() {
    let world = world();
    let connection = support::server::open_db(world.server.database());
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version");
    assert_eq!(version, 30, "a new server migration must update this check");
    let preview_action: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'transition_previews'",
            [],
            |row| row.get(0),
        )
        .expect("schema");
    assert!(
        !preview_action
            .as_deref()
            .unwrap_or_default()
            .contains("'leave'"),
        "no schema change adds a leave preview action"
    );
    let tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name LIKE 'leave%'",
            [],
            |row| row.get(0),
        )
        .expect("tables");
    assert_eq!(tables, 0);
}

#[test]
fn cycle50_leave_preview_route_uses_wal_reader_while_writer_locked() {
    // ARCH50-003: POST /v1/channels/{id}/transitions/preview with action=leave
    // must run on the pooled WAL reader, so it succeeds immediately even while
    // the single SQLite writer thread is actively blocked on a BEGIN IMMEDIATE
    // write lock held by another connection.
    let world = world();
    let locker = support::server::open_db(world.server.database());
    locker
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("acquire external write lock");

    // Occupy the single SQLite writer thread with a mutating request (duty
    // creation enters BEGIN IMMEDIATE and blocks on `locker`).
    let addr = world.server.address;
    let channel_id = world.channel_id.clone();
    let admin_token = world.admin_token.clone();
    let admin_agent = world.admin_agent.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let blocker = std::thread::spawn(move || {
        let res = post(
            addr,
            &format!("/v1/channels/{channel_id}/duties"),
            &json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "name": "writer-blocker",
                "holder_agent_id": admin_agent,
            }),
            Some(&admin_token),
        );
        let _ = done_tx.send(res);
    });
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(
        done_rx.try_recv().is_err(),
        "mutating duty request must still be blocked on the single writer"
    );

    // While the single writer is blocked, the stateless `leave` preview must
    // complete immediately on a pooled WAL reader.
    let started = std::time::Instant::now();
    let (status, preview) = post(
        world.server.address,
        &format!("/v1/channels/{}/transitions/preview", world.channel_id),
        &json!({
            "action": "leave",
            "session_id": world.admin_session,
        }),
        Some(&world.admin_token),
    );
    let elapsed = started.elapsed();
    assert!(
        done_rx.try_recv().is_err(),
        "single writer must still be blocked while leave preview completed (elapsed={elapsed:?})"
    );
    locker
        .execute_batch("ROLLBACK;")
        .expect("release write lock");
    blocker.join().expect("blocker thread");
    let _ = done_rx.recv();

    assert_eq!(
        status, 200,
        "leave preview must succeed on WAL reader while writer is blocked: {preview}"
    );
    assert_eq!(preview["action"].as_str(), Some("leave"));
    let stale_preview_id = preview["preview_id"].as_str().expect("preview id");
    // Because the blocked duty creation for `admin_agent` committed only after
    // `leave` preview finished on the WAL reader, applying the stale token must
    // fail closed with 409 `stale_revision`.
    let (stale_status, stale_body) = post(
        world.server.address,
        &format!("/v1/channels/{}/transitions", world.channel_id),
        &json!({
            "action": "leave",
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": stale_preview_id,
            "session_id": world.admin_session,
        }),
        Some(&world.admin_token),
    );
    assert_eq!(
        stale_status, 409,
        "pre-duty reader preview must be rejected as stale after duty commit: {stale_body}"
    );
    assert_eq!(
        stale_body["error"]["code"].as_str(),
        Some("stale_revision"),
        "{stale_body}"
    );
    // A fresh leave preview via the WAL reader includes the new duty and applies cleanly.
    let (fresh_status, fresh_preview) = post(
        world.server.address,
        &format!("/v1/channels/{}/transitions/preview", world.channel_id),
        &json!({
            "action": "leave",
            "session_id": world.admin_session,
        }),
        Some(&world.admin_token),
    );
    assert_eq!(fresh_status, 200, "{fresh_preview}");
    let fresh_id = fresh_preview["preview_id"].as_str().expect("fresh id");
    let (apply_status, applied) = post(
        world.server.address,
        &format!("/v1/channels/{}/transitions", world.channel_id),
        &json!({
            "action": "leave",
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": fresh_id,
            "session_id": world.admin_session,
        }),
        Some(&world.admin_token),
    );
    assert_eq!(
        apply_status, 200,
        "apply after fresh reader preview: {applied}"
    );
}
