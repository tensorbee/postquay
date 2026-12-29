//! F-039 human account leave on the real `postquay serve` binary.
//!
//! Synthetic accounts, devices, one-use invites and a disposable
//! temporary database only. No real identity provider, channel, message or
//! credential is contacted. The tests prove the account-keyed transaction, the
//! last-channel-admin guard, the uniform 404, replay idempotency and that
//! organisation device grants are not revoked.

mod support;

use serde_json::{Value, json};
use support::server::{
    OrganisationSeed, TestServer, config_text, invite, patch, post, private_tempdir,
    wait_until_ready,
};

const ORG: &str = "88888888-8888-4888-8888-888888888888";
const ORG_TWO: &str = "77777777-7777-4777-8777-777777777777";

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

fn start_two_orgs() -> TestServer {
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
        "invite": invite(server.address, subject, organisation),"device": {"hostname_label": hostname, "platform": "linux"},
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

fn device(value: &Value) -> String {
    value["device"]["device_id"]
        .as_str()
        .expect("device id")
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
) -> (String, String, String, String) {
    add_member(server, admin_token, subject);
    let value = exchange(server, subject, hostname, ORG);
    let token = access(&value);
    let account_id = account(&value);
    let device_id = device(&value);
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
    (token, account_id, device_id, agent_id)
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

fn publish_question(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    recipient: &str,
) -> String {
    let message_id = uuid::Uuid::new_v4().to_string();
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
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
        Some(token),
    );
    assert_eq!(status, 201, "{body}");
    message_id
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

fn account_leave(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/account-leave"),
        body,
        Some(token),
    )
}

fn leave_body(operation_id: &str, transfer: Option<&str>) -> Value {
    let mut body = json!({"operation_id": operation_id});
    if let Some(transfer) = transfer {
        body["transfer_admin_to_agent_id"] = json!(transfer);
    }
    body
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

fn receipt_count(server: &TestServer, channel_id: &str, kind: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT count(*) FROM mutation_receipts WHERE channel_id = ?1 AND kind = ?2",
            rusqlite::params![channel_id, kind],
            |row| row.get(0),
        )
        .expect("receipt count")
}

fn membership_state(server: &TestServer, channel_id: &str, agent_id: &str) -> String {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT state FROM channel_memberships WHERE channel_id = ?1 AND agent_id = ?2",
            rusqlite::params![channel_id, agent_id],
            |row| row.get(0),
        )
        .expect("membership state")
}

fn membership_role(server: &TestServer, channel_id: &str, agent_id: &str) -> String {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT role FROM channel_memberships WHERE channel_id = ?1 AND agent_id = ?2",
            rusqlite::params![channel_id, agent_id],
            |row| row.get(0),
        )
        .expect("membership role")
}

fn agent_state(server: &TestServer, channel_id: &str, agent_id: &str) -> (String, Option<String>) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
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

fn open_sessions(server: &TestServer, channel_id: &str, agent_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT count(*) FROM agent_sessions
             WHERE channel_id = ?1 AND agent_id = ?2 AND ended_at IS NULL",
            rusqlite::params![channel_id, agent_id],
            |row| row.get(0),
        )
        .expect("session count")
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

fn active_claims(server: &TestServer, channel_id: &str, agent_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT count(*) FROM claims
             WHERE channel_id = ?1 AND holder_agent_id = ?2 AND state = 'active'",
            rusqlite::params![channel_id, agent_id],
            |row| row.get(0),
        )
        .expect("claims")
}

fn active_device_grants(server: &TestServer, account_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .query_row(
            "SELECT count(*) FROM device_org_grants
             WHERE account_id = ?1 AND state = 'active'",
            rusqlite::params![account_id],
            |row| row.get(0),
        )
        .expect("device grants")
}

struct World {
    server: TestServer,
    admin_token: String,
    _admin_account: String,
    admin_agent: String,
    admin_session: String,
    member_token: String,
    member_account: String,
    _member_device: String,
    member_agent: String,
    member_session: String,
    _third_token: String,
    _third_agent: String,
    _third_session: String,
    channel_id: String,
}

fn world() -> World {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a", ORG);
    let admin_token = access(&admin);
    let admin_account = account(&admin);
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

    let (member_token, member_account, member_device, member_agent) = join(
        &server,
        &admin_token,
        &channel_id,
        "subject-b",
        "builder",
        "host-b",
    );
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);
    let (third_token, _third_account, _third_device, third_agent) = join(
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
        _admin_account: admin_account,
        admin_agent,
        admin_session,
        member_token,
        member_account,
        _member_device: member_device,
        member_agent,
        member_session,
        _third_token: third_token,
        _third_agent: third_agent,
        _third_session: third_session,
        channel_id,
    }
}

#[test]
fn account_leave_revokes_membership_sessions_agents_work_and_role() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let question = publish_question(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        "builder",
    );
    let duty = create_duty(
        server,
        &world.admin_token,
        channel_id,
        "release",
        &world.member_agent,
    );
    let (status, granted) = grant_role(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        &world.member_agent,
        0,
    );
    assert_eq!(status, 201, "{granted}");
    let (status, claimed) = claim(
        server,
        &world.member_token,
        channel_id,
        &question,
        &world.member_session,
    );
    assert_eq!(status, 201, "{claimed}");
    assert_eq!(active_claims(server, channel_id, &world.member_agent), 1);

    let operation_id = uuid::Uuid::new_v4().to_string();
    let body = leave_body(&operation_id, None);
    let (status, left) = account_leave(server, &world.member_token, channel_id, &body);
    assert_eq!(status, 200, "{left}");
    assert_eq!(left["state"].as_str(), Some("left"));
    assert_eq!(
        left["account_id"].as_str(),
        Some(world.member_account.as_str())
    );
    assert_eq!(left["revoked_agents"], json!([world.member_agent.clone()]));
    assert_eq!(left["sessions_ended"].as_i64(), Some(1));
    assert_eq!(left["admin_transferred_to_agent_id"], Value::Null);
    assert_eq!(left["replayed"].as_bool(), Some(false));
    assert!(left["event_id"].as_str().is_some());

    assert_eq!(
        membership_state(server, channel_id, &world.member_agent),
        "revoked"
    );
    assert_eq!(open_sessions(server, channel_id, &world.member_agent), 0);
    let (agent, retired_at) = agent_state(server, channel_id, &world.member_agent);
    assert_eq!(agent, "retired");
    assert!(retired_at.is_some());
    assert_eq!(active_claims(server, channel_id, &world.member_agent), 0);
    assert_eq!(
        work_row(server, channel_id, &question),
        (None, 2),
        "returned work keeps its revision + 1"
    );
    assert_eq!(
        duty_row(server, channel_id, &duty),
        (None, 2),
        "returned duty keeps its revision + 1"
    );
    assert_eq!(
        coordinator_row(server, channel_id),
        (None, 2),
        "the held role clears to vacant with revision + 1"
    );
    assert_eq!(event_count(server, "account_left", channel_id), 1);
    assert_eq!(event_count(server, "member_left", channel_id), 0);
    assert_eq!(receipt_count(server, channel_id, "account_leave"), 1);
    assert_eq!(count(server, "messages", channel_id), 1);
    assert_eq!(active_device_grants(server, &world.member_account), 1);

    let notices: i64 = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT count(*) FROM notice_receipts
             WHERE channel_id = ?1 AND event_id = ?2 AND notice = 'change'",
            rusqlite::params![channel_id, left["event_id"].as_str().expect("event id")],
            |row| row.get(0),
        )
        .expect("notices");
    assert_eq!(notices, 2, "one change notice per remaining member");

    // A byte-identical replay returns the receipt without a second event.
    let (status, replayed) = account_leave(server, &world.member_token, channel_id, &body);
    assert_eq!(status, 200, "{replayed}");
    assert_eq!(replayed["replayed"].as_bool(), Some(true));
    assert_eq!(event_count(server, "account_left", channel_id), 1);
    assert_eq!(receipt_count(server, channel_id, "account_leave"), 1);

    // The member's session is closed, so a body carrying it is refused before
    // any lookup.
    let (status, refused) = account_leave(
        server,
        &world.member_token,
        channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
        }),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("operator_forbidden")
    );
}

#[test]
fn a_person_with_many_agents_can_leave() {
    let world = world();
    let agents = 99;
    rusqlite::Connection::open(world.server.database())
        .expect("database")
        .execute_batch(&format!(
            "CREATE TEMP TABLE n AS WITH RECURSIVE n(i) AS
                 (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {agents})
             SELECT printf('00000000-0000-4000-8000-%012d', i) AS id FROM n;
             INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
             SELECT n.id, a.channel_id, a.account_id, 'active', a.created_at
             FROM n, channel_agents a WHERE a.agent_id = '{agent}';
             INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, state, visible_from_seq,
                  joined_at)
             SELECT m.channel_id, n.id, m.account_id, m.device_id, m.role, m.state,
                    m.visible_from_seq, m.joined_at
             FROM n, channel_memberships m WHERE m.agent_id = '{agent}';",
            agent = world.member_agent
        ))
        .expect("agents");
    let operation = uuid::Uuid::new_v4().to_string();
    let body = leave_body(&operation, None);
    let leave = || account_leave(&world.server, &world.member_token, &world.channel_id, &body);
    let (status, left) = leave();
    assert_eq!(status, 200, "{left}");
    let names = left["revoked_agents"].as_array().expect("agents").len();
    assert_eq!(names, agents + 1);
    let (status, again) = leave();
    assert_eq!(status, 200, "{again}");
    assert_eq!(left["revoked_agents"], again["revoked_agents"]);
}

#[test]
fn the_last_channel_admin_needs_a_transfer_and_promotes_it() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    let operation_id = uuid::Uuid::new_v4().to_string();
    let (status, refused) = account_leave(
        server,
        &world.admin_token,
        channel_id,
        &leave_body(&operation_id, None),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("last_admin"));
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "active",
        "the refused last-admin leave writes nothing"
    );
    assert_eq!(event_count(server, "account_left", channel_id), 0);

    let operation_id = uuid::Uuid::new_v4().to_string();
    let (status, left) = account_leave(
        server,
        &world.admin_token,
        channel_id,
        &leave_body(&operation_id, Some(&world.member_agent)),
    );
    assert_eq!(status, 200, "{left}");
    assert_eq!(
        left["admin_transferred_to_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(
        membership_role(server, channel_id, &world.member_agent),
        "admin"
    );
    assert_eq!(
        membership_state(server, channel_id, &world.admin_agent),
        "revoked"
    );
    assert_eq!(event_count(server, "account_left", channel_id), 1);

    // A target that is not another active membership is refused.
    let (status, refused) = account_leave(
        server,
        &world.member_token,
        channel_id,
        &leave_body(
            &uuid::Uuid::new_v4().to_string(),
            Some(&uuid::Uuid::new_v4().to_string()),
        ),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("successor_revoked"));
}

fn restart_with(server: TestServer, edit: impl FnOnce(&rusqlite::Connection)) -> TestServer {
    let (_, _, directory) = server.stop_keep_directory();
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

#[test]
fn a_disabled_org_member_does_not_satisfy_the_last_admin_guard() {
    let world = world();
    let member_agent = world.member_agent.clone();
    let member_account = world.member_account.clone();
    let admin_token = world.admin_token.clone();
    let channel_id = world.channel_id.clone();

    // Promote the member to a second channel admin, then disable the member's
    // organisation membership. The channel membership stays active, which is
    // exactly the state the old guard counted as another administrator.
    let fixture_channel = channel_id.clone();
    let fixture_agent = member_agent.clone();
    let server = restart_with(world.server, move |connection| {
        connection
            .execute(
                "UPDATE channel_memberships SET role = 'admin'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                rusqlite::params![&fixture_channel, &fixture_agent],
            )
            .expect("promote the member");
    });
    let (status, disabled) = patch(
        server.address,
        &format!("/v1/admin/members/{member_account}"),
        &json!({"state": "disabled"}),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{disabled}");
    assert_eq!(disabled["state"].as_str(), Some("disabled"));

    // The admin is the last usable human channel admin; the disabled member's
    // active channel admin row must not satisfy the guard.
    let (status, refused) = account_leave(
        &server,
        &admin_token,
        &channel_id,
        &leave_body(&uuid::Uuid::new_v4().to_string(), None),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("last_admin"));
    assert_eq!(
        membership_state(&server, &channel_id, &world.admin_agent),
        "active",
        "the refused leave writes nothing"
    );
    assert_eq!(event_count(&server, "account_left", &channel_id), 0);
}

#[test]
fn a_disabled_org_member_is_not_a_valid_transfer_target() {
    let world = world();
    let member_agent = world.member_agent.clone();
    let member_account = world.member_account.clone();
    let admin_token = world.admin_token.clone();
    let channel_id = world.channel_id.clone();

    let fixture_channel = channel_id.clone();
    let fixture_agent = member_agent.clone();
    let server = restart_with(world.server, move |connection| {
        connection
            .execute(
                "UPDATE channel_memberships SET role = 'admin'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                rusqlite::params![&fixture_channel, &fixture_agent],
            )
            .expect("promote the member");
    });
    let (status, disabled) = patch(
        server.address,
        &format!("/v1/admin/members/{member_account}"),
        &json!({"state": "disabled"}),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{disabled}");

    // Naming the disabled member as successor must not promote it.
    let (status, refused) = account_leave(
        &server,
        &admin_token,
        &channel_id,
        &leave_body(&uuid::Uuid::new_v4().to_string(), Some(&member_agent)),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("successor_revoked"));
    assert_eq!(
        membership_role(&server, &channel_id, &member_agent),
        "admin",
        "the fixture role is unchanged"
    );
    assert_eq!(
        membership_state(&server, &channel_id, &world.admin_agent),
        "active",
        "the refused leave writes nothing"
    );
    assert_eq!(event_count(&server, "account_left", &channel_id), 0);
}

#[test]
fn an_uncertain_effect_refuses_the_account_leave() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;
    let work_id = publish_question(
        server,
        &world.admin_token,
        channel_id,
        &world.admin_session,
        "builder",
    );
    let (status, claimed) = claim(
        server,
        &world.member_token,
        channel_id,
        &work_id,
        &world.member_session,
    );
    assert_eq!(status, 201, "{claimed}");
    let lease_id = claimed["lease_id"].as_str().expect("lease").to_owned();
    let fencing = claimed["fencing"].as_i64().expect("fencing");
    let effect_id = uuid::Uuid::new_v4().to_string();
    let (status, recorded) = record_effect(
        server,
        &world.member_token,
        channel_id,
        &lease_id,
        &world.member_session,
        fencing,
        &effect_id,
        "started",
    );
    assert_eq!(status, 201, "{recorded}");

    let (status, refused) = account_leave(
        server,
        &world.member_token,
        channel_id,
        &leave_body(&uuid::Uuid::new_v4().to_string(), None),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("effect_uncertain"));
    assert_eq!(
        membership_state(server, channel_id, &world.member_agent),
        "active"
    );
    assert_eq!(active_claims(server, channel_id, &world.member_agent), 1);

    // It stays the agent's to settle when the work is no longer in its hands.
    rusqlite::Connection::open(server.database())
        .expect("database")
        .execute("UPDATE work_assignments SET holder_agent_id = NULL", [])
        .expect("work without a holder");
    let (status, refused) = account_leave(
        server,
        &world.member_token,
        channel_id,
        &leave_body(&uuid::Uuid::new_v4().to_string(), None),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("effect_uncertain"));
}

#[test]
fn a_non_member_and_another_organisation_get_the_uniform_not_found() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // A subject in the organisation who never joined the channel.
    add_member(server, &world.admin_token, "subject-d");
    let outsider = exchange(server, "subject-d", "host-d", ORG);
    let outsider_token = access(&outsider);
    let (status, refused) = account_leave(
        server,
        &outsider_token,
        channel_id,
        &leave_body(&uuid::Uuid::new_v4().to_string(), None),
    );
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_found"));

    // A member of the channel who is signed in to another organisation, where
    // they belong too.
    let server = &start_two_orgs();
    let admin_token = access(&exchange(server, "subject-a", "host-a", ORG));
    let channel = create_channel(server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let (token, account_id, ..) = join(
        server,
        &admin_token,
        channel_id,
        "subject-b",
        "builder",
        "host-b",
    );
    let other_admin = access(&exchange(server, "subject-e", "host-e", ORG_TWO));
    let (status, added) = post(
        server.address,
        "/v1/admin/members",
        &json!({"role": "member", "kind": "human", "account_id": account_id}),
        Some(&other_admin),
    );
    assert_eq!(status, 201, "{added}");
    let elsewhere = access(&exchange(server, "subject-b", "host-b", ORG_TWO));
    let leave = leave_body(&uuid::Uuid::new_v4().to_string(), None);
    let (status, refused) = account_leave(server, &elsewhere, channel_id, &leave);
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_found"));
    let (status, left) = account_leave(server, &token, channel_id, &leave);
    assert_eq!(status, 200, "{left}");
    // The stored answer is not given to the other organisation either.
    let (status, refused) = account_leave(server, &elsewhere, channel_id, &leave);
    assert_eq!(status, 404, "{refused}");
    let (status, replayed) = account_leave(server, &token, channel_id, &leave);
    assert_eq!(status, 200, "{replayed}");
}

#[test]
fn account_leave_adds_no_server_migration() {
    let world = world();
    let connection = rusqlite::Connection::open(world.server.database()).expect("database");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version");
    assert_eq!(version, 19, "a new server migration must update this check");
    let tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE type = 'table' AND (name LIKE 'account_leave%'
                 OR name LIKE 'account%leave%')",
            [],
            |row| row.get(0),
        )
        .expect("tables");
    assert_eq!(tables, 0);
}
