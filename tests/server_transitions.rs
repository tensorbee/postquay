//! F-035 transfer preview, proposal, duty and override integration tests.
//!
//! Synthetic accounts, devices and an in-process OIDC issuer only. No real
//! identity provider, channel or message is contacted. The real `postquay
//! serve` binary and a disposable temporary database are used.

mod support;

use serde_json::{Value, json};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, delete, get, post, private_tempdir, wait_until_ready,
};

const ORG: &str = "66666666-6666-4666-8666-666666666666";

fn start(issuer: &TestIssuer) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [OrganisationSeed {
        id: ORG,
        name: "Synthetic",
        bootstrap_subject: "subject-a",
    }];
    std::fs::write(
        &config,
        config_text(directory.path(), "127.0.0.1:0", issuer.issuer(), &seeds),
    )
    .expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    hostname: &str,
) -> Value {
    let token = issuer.browser_token(subject, nonce);
    let body = json!({
        "id_token": token,
        "flow": "browser",
        "nonce": nonce,
        "organisation_id": ORG,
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

fn add_member(server: &TestServer, issuer: &TestIssuer, admin_token: &str, subject: &str) {
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({"role": "member", "kind": "human", "issuer": issuer.issuer(), "subject": subject}),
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
    issuer: &TestIssuer,
    admin_token: &str,
    channel_id: &str,
    subject: &str,
    agent_name: &str,
    nonce: &str,
    hostname: &str,
) -> (String, String, String) {
    add_member(server, issuer, admin_token, subject);
    let value = exchange(server, issuer, subject, nonce, hostname);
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

fn status_reply(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    thread_root: &str,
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
            "kind": "status",
            "reply_to": thread_root,
            "subject": "open",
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

fn create_duty(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/duties"),
        body,
        Some(token),
    )
}

fn override_proposal(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    body: &Value,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions/override"),
        body,
        Some(token),
    )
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

fn policy(server: &TestServer, token: &str, channel_id: &str, self_request: i64) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/coordination/policy"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "self_request": self_request,
        }),
        Some(token),
    )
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

struct World {
    _issuer: TestIssuer,
    server: TestServer,
    admin_token: String,
    admin_agent: String,
    admin_session: String,
    member_token: String,
    _member_account: String,
    member_agent: String,
    member_session: String,
    third_token: String,
    third_agent: String,
    third_session: String,
    channel_id: String,
}

fn world() -> World {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "host-a");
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

    let (member_token, member_account, member_agent) = join(
        &server,
        &issuer,
        &admin_token,
        &channel_id,
        "subject-b",
        "builder",
        "nonce-b",
        "host-b",
    );
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);
    let (third_token, _third_account, third_agent) = join(
        &server,
        &issuer,
        &admin_token,
        &channel_id,
        "subject-c",
        "reviewer",
        "nonce-c",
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

    World {
        _issuer: issuer,
        server,
        admin_token,
        admin_agent,
        admin_session,
        member_token,
        _member_account: member_account,
        member_agent,
        member_session,
        third_token,
        third_agent,
        third_session,
        channel_id,
    }
}

#[test]
fn absent_predecessor_pending_consent_leaves_ownership_intact() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // A question addressed to the admin makes the admin the work holder.
    let work_id = question(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        "infra",
    );
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    // The predecessor has no open session.
    let (status, ended) = delete(
        server.address,
        &format!("/v1/sessions/{}", world.admin_session),
        Some(&world.admin_token),
    );
    assert_eq!(status, 200, "{ended}");

    let operation_id = uuid::Uuid::new_v4().to_string();
    let (status, previewed) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "request",
            "session_id": world.member_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "include_coordinator": true,
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    assert_eq!(previewed["action"].as_str(), Some("request"));
    assert_eq!(previewed["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        previewed["required_approvals"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(previewed["preapproved"].as_array().map(Vec::len), Some(1));
    let warnings = previewed["warnings"].as_array().expect("warnings");
    assert!(
        warnings
            .iter()
            .any(|warning| warning == "predecessor_unavailable")
    );
    assert!(warnings.iter().any(|warning| warning == "handover_missing"));
    assert_eq!(previewed["impact"]["coordinator"].as_bool(), Some(true));
    assert_eq!(previewed["impact"]["work_count"].as_i64(), Some(1));

    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (status, applied) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": operation_id,
            "preview_id": preview_id,
            "action": "request",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    assert_eq!(applied["state"].as_str(), Some("pending"));
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal id")
        .to_owned();

    // Pending consent leaves ownership and revisions intact.
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(
        coordinator_row(server, channel_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
    let view = coordination(server, &world.member_token, channel_id);
    assert_eq!(
        view["coordinator"]["holder_agent_id"].as_str(),
        Some(world.admin_agent.as_str())
    );
    assert_eq!(view["coordinator"]["revision"].as_i64(), Some(1));
    let assignment = view["assignments"]
        .as_array()
        .expect("assignments")
        .iter()
        .find(|assignment| assignment["work_id"].as_str() == Some(work_id.as_str()))
        .expect("assignment");
    assert_eq!(
        assignment["holder_agent_id"].as_str(),
        Some(world.admin_agent.as_str())
    );
    assert_eq!(assignment["revision"].as_i64(), Some(1));
    assert_eq!(assignment["reconcile_required"].as_bool(), Some(false));
    let proposals = view["pending_proposals"].as_array().expect("proposals");
    assert_eq!(proposals.len(), 1);
    assert_eq!(
        proposals[0]["proposal_id"].as_str(),
        Some(proposal_id.as_str())
    );
    assert_eq!(proposals[0]["state"].as_str(), Some("pending"));
    assert_eq!(proposals[0]["item_count"].as_i64(), Some(2));
    assert_eq!(view["permissions"]["can_accept"].as_bool(), Some(false));
    // The outgoing holder is the side that must still accept, so its own view
    // reports that it can accept.
    let holder_view = coordination(server, &world.admin_token, channel_id);
    assert_eq!(
        holder_view["permissions"]["can_accept"].as_bool(),
        Some(true)
    );

    // A repeated operation returns the stored proposal without a second row.
    let (status, replayed) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": operation_id,
            "preview_id": preview_id,
            "action": "request",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 200, "{replayed}");
    assert_eq!(replayed["replayed"].as_bool(), Some(true));
    assert_eq!(replayed["proposal_id"].as_str(), Some(proposal_id.as_str()));
    assert_eq!(count(server, "transfer_proposals", channel_id), 1);
}

#[test]
fn stale_preview_and_revoked_successor_are_refused_without_a_write() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        "infra",
    );

    let (status, previewed) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "request",
            "session_id": world.member_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let stale_preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    // Another commit advances the work revision after the preview.
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .execute(
            "UPDATE work_assignments SET revision = 2
             WHERE channel_id = ?1 AND work_id = ?2",
            rusqlite::params![channel_id, work_id],
        )
        .expect("advance revision");
    drop(connection);

    let (status, stale) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": stale_preview_id,
            "action": "request",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 409, "{stale}");
    assert_eq!(stale["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(stale["reason"].as_str(), Some("revision_changed"));
    assert_eq!(count(server, "transfer_proposals", channel_id), 0);

    // A fresh preview creates a pending proposal, then the successor is revoked
    // before its accept.
    let (status, previewed) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "request",
            "session_id": world.member_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
        }),
    );
    assert_eq!(status, 200, "{previewed}");
    let preview_id = previewed["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (status, applied) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "action": "request",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal id")
        .to_owned();
    let (status, accept_preview) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{accept_preview}");
    let accept_preview_id = accept_preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .execute(
            "UPDATE channel_memberships SET state = 'revoked'
             WHERE channel_id = ?1 AND agent_id = ?2",
            rusqlite::params![channel_id, world.member_agent],
        )
        .expect("revoke successor");
    drop(connection);
    let (status, revoked) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": accept_preview_id,
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 409, "{revoked}");
    assert_eq!(revoked["error"]["code"].as_str(), Some("successor_revoked"));
    assert_eq!(count(server, "proposal_approvals", channel_id), 1);
}

#[test]
fn an_accept_is_refused_when_the_proposal_revision_changed() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        "infra",
    );
    let (status, previewed) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "request",
            "session_id": world.member_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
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
            "action": "request",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal id")
        .to_owned();

    // The incoming side's accept preview is bound to the proposal's revision.
    let (status, accept_preview) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{accept_preview}");
    let accept_preview_id = accept_preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();

    // Another commit advances the work revision after the proposal was created.
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .execute(
            "UPDATE work_assignments SET revision = 2
             WHERE channel_id = ?1 AND work_id = ?2",
            rusqlite::params![channel_id, work_id],
        )
        .expect("advance revision");
    drop(connection);

    let (status, stale) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": accept_preview_id,
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 409, "{stale}");
    assert_eq!(stale["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(stale["reason"].as_str(), Some("revision_changed"));

    // A fresh accept preview compares the proposal's expected revision.
    let (status, stale) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 409, "{stale}");
    assert_eq!(stale["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(stale["reason"].as_str(), Some("revision_changed"));
    assert_eq!(count(server, "proposal_approvals", channel_id), 1);
    let (state, revision) = work_row(server, channel_id, &work_id);
    assert_eq!(state.as_deref(), Some(world.admin_agent.as_str()));
    assert_eq!(revision, 2);
}

#[test]
fn a_status_reply_clears_the_handover_warning_only_in_a_selected_work_thread() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let selected = question(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        "infra",
    );
    let unrelated = question(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        "infra",
    );
    let in_thread = status_reply(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        &selected,
    );

    // A status reply in the selected work thread clears the warning.
    let (status, cleared) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "work_ids": [selected],
            "handover_ref": in_thread,
        }),
    );
    assert_eq!(status, 200, "{cleared}");
    let warnings = cleared["warnings"].as_array().expect("warnings");
    assert!(!warnings.iter().any(|warning| warning == "handover_missing"));

    // A reply in an unrelated thread does not count.
    let (status, warned) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "work_ids": [unrelated],
            "handover_ref": in_thread,
        }),
    );
    assert_eq!(status, 200, "{warned}");
    let warnings = warned["warnings"].as_array().expect("warnings");
    assert!(warnings.iter().any(|warning| warning == "handover_missing"));

    // A standalone status is still accepted for any selection.
    let standalone = status_message(server, &world.admin_token, channel_id, &world.admin_session);
    let (status, cleared) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "work_ids": [unrelated],
            "handover_ref": standalone,
        }),
    );
    assert_eq!(status, 200, "{cleared}");
    let warnings = cleared["warnings"].as_array().expect("warnings");
    assert!(!warnings.iter().any(|warning| warning == "handover_missing"));
}

#[test]
fn self_promotion_is_impossible_and_the_override_is_confirmed_and_audited() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // Vacate the role, then set the channel policy to self_request = 0: neither
    // request nor grant lets a member take the role alone.
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .execute(
            "UPDATE channel_coordinators
             SET holder_agent_id = NULL, revision = 2
             WHERE channel_id = ?1",
            rusqlite::params![channel_id],
        )
        .expect("vacate role");
    drop(connection);
    let (status, updated) = policy(server, &world.admin_token, channel_id, 0);
    assert_eq!(status, 200, "{updated}");
    let (status, refused) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/coordination/request"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "revision": 2,
        }),
        Some(&world.member_token),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("grant_required"));
    let (status, refused) = grant_role(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        &world.member_agent,
        2,
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));

    // The admin fills the role again so the request proposal has an outgoing
    // holder.
    let (status, granted) = grant_role(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        &world.admin_agent,
        2,
    );
    assert_eq!(status, 201, "{granted}");

    // A request proposal for the occupied role still needs the holder's side.
    let work_id = question(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        "infra",
    );
    let (status, previewed) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "request",
            "session_id": world.member_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
            "include_coordinator": true,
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
            "action": "request",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    assert_eq!(applied["state"].as_str(), Some("pending"));
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal id")
        .to_owned();
    let (status, refused) = preview(
        server,
        &world.third_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.third_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));
    assert_eq!(
        coordinator_row(server, channel_id),
        (Some(world.admin_agent.clone()), 3)
    );

    // An override preview never accepts an agent session.
    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "override",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "work_ids": [work_id],
        }),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    // An override preview for a work transfer without a handover reference must
    // carry reconcile_required.
    let (status, refused) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "override",
            "target_agent_id": world.third_agent,
            "work_ids": [work_id],
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("handover_required"));
    let (status, override_preview) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "override",
            "target_agent_id": world.third_agent,
            "work_ids": [work_id],
            "reconcile_required": true,
        }),
    );
    assert_eq!(status, 200, "{override_preview}");
    let override_preview_id = override_preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    // An agent session can never carry the operator override, even if a caller
    // submits a session-bound body directly.
    let (status, refused) = override_proposal(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": override_preview_id,
            "reason": "predecessor unavailable",
            "confirm": format!("OVERRIDE {}", &channel_id[..8]),
            "reconcile_required": true,
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("operator_forbidden")
    );
    let operation_id = uuid::Uuid::new_v4().to_string();
    let (status, refused) = override_proposal(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": operation_id,
            "preview_id": override_preview_id,
            "reason": "predecessor unavailable",
            "confirm": "OVERRIDE WRONG",
            "reconcile_required": true,
        }),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("confirmation_required")
    );
    let phrase = format!("OVERRIDE {}", &channel_id[..8]);
    let (status, overridden) = override_proposal(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": operation_id,
            "preview_id": override_preview_id,
            "reason": "predecessor unavailable",
            "confirm": phrase,
            "reconcile_required": true,
        }),
    );
    assert_eq!(status, 201, "{overridden}");
    assert_eq!(overridden["state"].as_str(), Some("approved"));
    assert_eq!(
        overridden["required_approvals"].as_array().map(Vec::len),
        Some(1)
    );
    let override_id = overridden["override_id"]
        .as_str()
        .expect("override id")
        .to_owned();
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let scope: String = connection
        .query_row(
            "SELECT scope_json FROM override_audit
             WHERE channel_id = ?1 AND override_id = ?2",
            rusqlite::params![channel_id, override_id],
            |row| row.get(0),
        )
        .expect("audit row");
    let scope: Value = serde_json::from_str(&scope).expect("scope json");
    assert_eq!(scope["reconcile_required"].as_bool(), Some(true));
    drop(connection);
    assert_eq!(count(server, "proposal_approvals", channel_id), 2);
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.admin_agent.clone()), 1)
    );
}

#[test]
fn duties_are_admin_only_unique_and_appear_in_the_read_view() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    let (status, refused) = create_duty(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "name": "Release reviewer",
        }),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));

    // An operator-only duty route never accepts a session-bound body.
    let (status, refused) = create_duty(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "name": "Build lead",
            "session_id": world.admin_session,
        }),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    let (status, created) = create_duty(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "name": "Release reviewer",
            "holder_agent_id": world.member_agent,
        }),
    );
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["revision"].as_i64(), Some(1));
    let duty_id = created["duty_id"].as_str().expect("duty id").to_owned();

    let (status, duplicate) = create_duty(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "name": "RELEASE REVIEWER",
        }),
    );
    assert_eq!(status, 409, "{duplicate}");
    assert_eq!(duplicate["error"]["code"].as_str(), Some("duty_exists"));

    let view = coordination(server, &world.member_token, channel_id);
    let duties = view["duties"].as_array().expect("duties");
    assert_eq!(duties.len(), 1);
    assert_eq!(duties[0]["duty_id"].as_str(), Some(duty_id.as_str()));
    assert_eq!(duties[0]["name"].as_str(), Some("Release reviewer"));
    assert_eq!(
        duties[0]["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(duties[0]["revision"].as_i64(), Some(1));
    assert_eq!(view["permissions"]["can_offer"].as_bool(), Some(true));
}

#[test]
fn handover_is_warned_only_when_work_or_duties_move() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        "infra",
    );
    let (status, duty) = create_duty(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "name": "Build lead",
            "holder_agent_id": world.admin_agent,
        }),
    );
    assert_eq!(status, 201, "{duty}");
    let duty_id = duty["duty_id"].as_str().expect("duty id").to_owned();
    let handover = status_message(server, &world.admin_token, channel_id, &world.admin_session);

    // A coordinator-only offer does not need a handover reference.
    let (status, coordinator_only) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "include_coordinator": true,
        }),
    );
    assert_eq!(status, 200, "{coordinator_only}");
    let warnings = coordinator_only["warnings"].as_array().expect("warnings");
    assert!(!warnings.iter().any(|warning| warning == "handover_missing"));

    // Work and duty without a reference warn.
    let (status, warned) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "work_ids": [work_id],
            "duty_ids": [duty_id],
        }),
    );
    assert_eq!(status, 200, "{warned}");
    let warnings = warned["warnings"].as_array().expect("warnings");
    assert!(warnings.iter().any(|warning| warning == "handover_missing"));

    // A committed status message clears the warning.
    let (status, cleared) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "offer",
            "session_id": world.admin_session,
            "target_agent_id": world.third_agent,
            "work_ids": [work_id],
            "duty_ids": [duty_id],
            "handover_ref": handover,
        }),
    );
    assert_eq!(status, 200, "{cleared}");
    let warnings = cleared["warnings"].as_array().expect("warnings");
    assert!(!warnings.iter().any(|warning| warning == "handover_missing"));
    assert_eq!(cleared["impact"]["duty_count"].as_i64(), Some(1));
}

#[test]
fn a_completing_accept_without_a_handover_reference_moves_nothing() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = question(
        server,
        &world.member_token,
        channel_id,
        &world.member_session,
        "infra",
    );
    let (status, previewed) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "request",
            "session_id": world.member_session,
            "target_agent_id": world.member_agent,
            "work_ids": [work_id],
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
            "action": "request",
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 201, "{applied}");
    let proposal_id = applied["proposal_id"]
        .as_str()
        .expect("proposal id")
        .to_owned();

    // The incoming side accepts first, leaving the outgoing side pending.
    let (status, first_preview) = preview(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{first_preview}");
    let (status, first) = apply(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": first_preview["preview_id"],
            "action": "accept",
            "session_id": world.member_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["state"].as_str(), Some("pending"));
    assert_eq!(first["approvals"].as_array().map(Vec::len), Some(1));

    // The outgoing holder accepts and both sides are complete.
    let (status, holder_preview) = preview(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "action": "accept",
            "session_id": world.admin_session,
            "proposal_id": proposal_id,
        }),
    );
    assert_eq!(status, 200, "{holder_preview}");
    let (status, completed) = apply(
        server,
        &world.admin_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": holder_preview["preview_id"],
            "action": "accept",
            "session_id": world.admin_session,
            "proposal_id": proposal_id,
        }),
    );
    // F-036: the completing accept commits the transfer, so a work transfer
    // without a committed handover reference is refused as a whole.
    assert_eq!(status, 409, "{completed}");
    assert_eq!(
        completed["error"]["code"].as_str(),
        Some("handover_required")
    );
    // Ownership is intact because the whole bundle rolled back.
    assert_eq!(
        work_row(server, channel_id, &work_id),
        (Some(world.admin_agent.clone()), 1)
    );
    assert_eq!(event_count(server, "work_transferred", channel_id), 0);
}
