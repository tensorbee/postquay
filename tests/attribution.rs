//! F-064 integration tests against the real `postquay serve` binary.
//!
//! Synthetic accounts, devices and labels only. The in-process OIDC issuer
//! provides tokens; no real identity provider, keyring or host data is used.

mod support;

use serde_json::{Value, json};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, delete, get, patch, post, private_tempdir,
    wait_until_ready,
};

const ORG_A: &str = "11111111-1111-4111-8111-111111111111";
const ORG_B: &str = "22222222-2222-4222-8222-222222222222";

fn start(issuer: &TestIssuer) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG_A,
            name: "Synthetic A",
            bootstrap_subject: "subject-a",
        },
        OrganisationSeed {
            id: ORG_B,
            name: "Synthetic B",
            bootstrap_subject: "subject-b",
        },
    ];
    std::fs::write(
        &config,
        config_text(directory.path(), "127.0.0.1:0", issuer.issuer(), &seeds),
    )
    .expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange_ok(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    organisation_id: Option<&str>,
    hostname: &str,
) -> Value {
    let token = issuer.browser_token(subject, nonce);
    let mut body = json!({
        "id_token": token,
        "flow": "browser",
        "nonce": nonce,
        "device": {"hostname_label": hostname, "platform": "linux"},
    });
    if let Some(organisation_id) = organisation_id {
        body["organisation_id"] = json!(organisation_id);
    }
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

fn add_member(
    server: &TestServer,
    issuer: &TestIssuer,
    admin_token: &str,
    subject: &str,
    role: &str,
) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": role,
            "kind": "human",
            "issuer": issuer.issuer(),
            "subject": subject,
        }),
        Some(admin_token),
    );
    assert_eq!(status, 201, "add member failed: {body}");
    body
}

fn create_channel(server: &TestServer, token: &str, agent: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/channels",
        &json!({"name": "pilot", "agent": agent}),
        Some(token),
    );
    assert_eq!(status, 201, "channel creation failed: {body}");
    body
}

fn create_session(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    agent_id: &str,
    tool: Option<&str>,
) -> (u16, Value) {
    let mut body = json!({"channel_id": channel_id, "agent_id": agent_id});
    if let Some(tool) = tool {
        body["tool_label"] = json!(tool);
    }
    post(server.address, "/v1/sessions", &body, Some(token))
}

#[test]
fn two_people_on_one_host_and_one_person_on_two_hosts() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "shared-host",
    );
    let a_token = access(&a);
    let a_account = account(&a);
    add_member(&server, &issuer, &a_token, "subject-b", "member");
    let b = exchange_ok(
        &server,
        &issuer,
        "subject-b",
        "nonce-b",
        Some(ORG_A),
        "shared-host",
    );
    let b_token = access(&b);
    let b_account = account(&b);

    let channel = create_channel(&server, &a_token, "infra");
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let a_agent = channel["agent_id"].as_str().expect("agent id");
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({"intended_account_id": b_account, "agent_name": "builder"}),
        Some(&a_token),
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
        Some(&b_token),
    );
    assert_eq!(status, 200, "{redeemed}");
    let b_agent = redeemed["agent_id"].as_str().expect("b agent");

    assert_eq!(
        create_session(&server, &a_token, channel_id, a_agent, Some("codex")).0,
        201
    );
    assert_eq!(
        create_session(&server, &b_token, channel_id, b_agent, None).0,
        201
    );
    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{roster}");
    let agents = roster["agents"].as_array().expect("agents");
    assert_eq!(agents.len(), 2, "two sessions on one host");
    assert!(
        agents
            .iter()
            .any(|agent| agent["account_id"] == a_account.as_str())
    );
    assert!(
        agents
            .iter()
            .any(|agent| agent["account_id"] == b_account.as_str())
    );
    assert_eq!(agents[0]["hostname"].as_str(), Some("shared-host"));
    assert_eq!(agents[1]["hostname"].as_str(), Some("shared-host"));
    assert_ne!(agents[0]["device_id"], agents[1]["device_id"]);

    // One person on two hosts: the same account and agent with a second
    // enrolled device. Agent names stay unique per channel.
    let a_two = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a2",
        Some(ORG_A),
        "second-host",
    );
    let a_two_token = access(&a_two);
    assert_eq!(
        create_session(&server, &a_two_token, channel_id, a_agent, None).0,
        201
    );
    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{roster}");
    let agents = roster["agents"].as_array().expect("agents");
    let mine: Vec<&Value> = agents
        .iter()
        .filter(|agent| agent["account_id"] == a_account.as_str())
        .collect();
    assert_eq!(mine.len(), 2, "one person on two hosts");
    assert_ne!(mine[0]["device_id"], mine[1]["device_id"]);
    assert_ne!(mine[0]["hostname"], mine[1]["hostname"]);
    let infra: Vec<&Value> = agents
        .iter()
        .filter(|agent| agent["name"] == "infra")
        .collect();
    assert_eq!(infra.len(), 2);
    assert!(infra.iter().all(|agent| {
        agent["agent"]
            .as_str()
            .is_some_and(|agent| agent.contains(" · "))
    }));
}

#[test]
fn session_lifecycle_and_offline_after_a_restart() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "host-a",
    );
    let token = access(&a);
    let channel = create_channel(&server, &token, "infra");
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");

    let (status, session) = create_session(&server, &token, channel_id, agent_id, Some("codex"));
    assert_eq!(status, 201, "{session}");
    assert_eq!(session["status"].as_str(), Some("active"));
    let session_id = session["session_id"].as_str().expect("session id");

    let (status, beat) = post(
        server.address,
        &format!("/v1/sessions/{session_id}/heartbeat"),
        &json!({}),
        Some(&token),
    );
    assert_eq!(status, 200, "{beat}");
    assert_eq!(beat["status"].as_str(), Some("active"));

    let (status, ended) = delete(
        server.address,
        &format!("/v1/sessions/{session_id}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{ended}");
    assert_eq!(ended["status"].as_str(), Some("offline"));

    let (status, closed) = post(
        server.address,
        &format!("/v1/sessions/{session_id}/heartbeat"),
        &json!({}),
        Some(&token),
    );
    assert_eq!(status, 409, "{closed}");
    assert_eq!(closed["error"]["code"].as_str(), Some("session_closed"));

    // A second session survives a restart and reads offline once its last_seen
    // is old. The row is never revived by a client reconnect.
    let (status, second) = create_session(&server, &token, channel_id, agent_id, None);
    assert_eq!(status, 201, "{second}");
    let second_id = second["session_id"].as_str().expect("session id");
    let database = server.database();
    {
        let connection = rusqlite::Connection::open(&database).expect("database");
        connection
            .execute(
                "UPDATE agent_sessions SET last_seen = '2020-01-01T00:00:00Z' WHERE session_id = ?1",
                rusqlite::params![second_id],
            )
            .expect("age session");
    }
    let server = server.restart();
    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&token),
    );
    assert_eq!(status, 200, "{roster}");
    let row = roster["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|agent| agent["session_id"] == second_id)
        .expect("session row");
    assert_eq!(row["status"].as_str(), Some("offline"));
}

#[test]
fn caller_identity_fields_are_rejected_and_labels_are_edited() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "host-a",
    );
    let token = access(&a);
    let device_id = a["device"]["device_id"].as_str().expect("device id");
    let channel = create_channel(&server, &token, "infra");
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");

    for body in [
        json!({
            "channel_id": channel_id,
            "agent_id": agent_id,
            "sender": "forged",
        }),
        json!({
            "channel_id": channel_id,
            "agent_id": agent_id,
            "username": "forged",
        }),
        json!({
            "channel_id": channel_id,
            "agent_id": agent_id,
            "hostname": "forged",
        }),
        json!({
            "channel_id": channel_id,
            "agent_id": agent_id,
            "account_id": "forged",
        }),
        json!({
            "channel_id": channel_id,
            "agent_id": agent_id,
            "device_id": "forged",
        }),
        json!({
            "channel_id": channel_id,
            "agent_id": agent_id,
            "agent_name": "forged",
        }),
        json!({
            "channel_id": channel_id,
            "agent_id": agent_id,
            "from": "forged",
        }),
    ] {
        let (status, value) = post(server.address, "/v1/sessions", &body, Some(&token));
        assert_eq!(status, 400, "{value}");
        assert_eq!(value["error"]["code"].as_str(), Some("invalid_payload"));
    }

    let (status, patched) = patch(
        server.address,
        &format!("/v1/devices/{device_id}"),
        &json!({"hostname_label": "renamed-host"}),
        Some(&token),
    );
    assert_eq!(status, 200, "{patched}");
    assert_eq!(patched["hostname_label"].as_str(), Some("renamed-host"));

    let (status, refused) = patch(
        server.address,
        &format!("/v1/devices/{device_id}"),
        &json!({"hostname_label": "line\nbreak"}),
        Some(&token),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_payload"));

    // A new session copies the edited alias; an existing snapshot is untouched.
    let (status, session) = create_session(&server, &token, channel_id, agent_id, None);
    assert_eq!(status, 201, "{session}");
    assert_eq!(session["hostname"].as_str(), Some("renamed-host"));
}

#[test]
fn rename_and_assign_preserve_old_snapshots_and_are_idempotent() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "host-a",
    );
    let a_token = access(&a);
    add_member(&server, &issuer, &a_token, "subject-b", "member");
    let b = exchange_ok(
        &server,
        &issuer,
        "subject-b",
        "nonce-b",
        Some(ORG_A),
        "host-b",
    );
    let b_token = access(&b);
    let b_account = account(&b);

    let channel = create_channel(&server, &a_token, "infra");
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    let (status, session) = create_session(&server, &a_token, channel_id, agent_id, None);
    assert_eq!(status, 201, "{session}");

    let (status, events) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{events}");
    let before = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| event["attribution"].clone())
        .collect::<Vec<_>>();

    let operation = uuid::Uuid::new_v4().to_string();
    let (status, renamed) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/agents/{agent_id}/rename"),
        &json!({"name": "ops", "operation_id": operation}),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{renamed}");
    assert_eq!(renamed["agent"].as_str(), Some("ops"));
    let (status, replay) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/agents/{agent_id}/rename"),
        &json!({"name": "ops", "operation_id": operation}),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["replayed"].as_bool(), Some(true));
    let (status, conflict) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/agents/{agent_id}/rename"),
        &json!({"name": "other", "operation_id": operation}),
        Some(&a_token),
    );
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"].as_str(),
        Some("operation_conflict")
    );

    let (status, events) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{events}");
    let after = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| event["attribution"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        after[..before.len()],
        before[..],
        "old snapshots never change"
    );

    let operation = uuid::Uuid::new_v4().to_string();
    let (status, assigned) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/agents/{agent_id}/assign"),
        &json!({"account_id": b_account, "operation_id": operation}),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{assigned}");
    assert_eq!(assigned["account_id"], b_account.as_str());

    // The old account lost channel access; the new account can read it.
    let (status, _) = get(
        server.address,
        &format!("/v1/channels/{channel_id}"),
        Some(&a_token),
    );
    assert_eq!(
        status, 404,
        "the reassigned agent's old account lost access"
    );
    let (status, detail) = get(
        server.address,
        &format!("/v1/channels/{channel_id}"),
        Some(&b_token),
    );
    assert_eq!(status, 200, "{detail}");
}

#[test]
fn assign_requires_an_active_device_grant_for_the_target_account() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "host-a",
    );
    let a_token = access(&a);
    // Pre-provision B before first sign-in: the account exists but has no
    // enrolled device or organisation grant yet.
    let b_member = add_member(&server, &issuer, &a_token, "subject-b", "member");
    let b_account = b_member["account_id"].as_str().expect("account id");

    let channel = create_channel(&server, &a_token, "infra");
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    assert_eq!(
        create_session(&server, &a_token, channel_id, agent_id, None).0,
        201
    );

    let (status, refused) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/agents/{agent_id}/assign"),
        &json!({"account_id": b_account, "operation_id": uuid::Uuid::new_v4().to_string()}),
        Some(&a_token),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("no_eligible_device")
    );

    // The same assign succeeds once B signs in and its device is granted for
    // this organisation.
    let b = exchange_ok(
        &server,
        &issuer,
        "subject-b",
        "nonce-b",
        Some(ORG_A),
        "host-b",
    );
    let b_token = access(&b);
    let b_device = b["device"]["device_id"].as_str().expect("device id");
    let (status, assigned) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/agents/{agent_id}/assign"),
        &json!({"account_id": b_account, "operation_id": uuid::Uuid::new_v4().to_string()}),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{assigned}");
    assert_eq!(assigned["account_id"], b_account);

    let (status, session) = create_session(&server, &b_token, channel_id, agent_id, None);
    assert_eq!(status, 201, "{session}");
    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&b_token),
    );
    assert_eq!(status, 200, "{roster}");
    let row = roster["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|row| row["agent_id"] == agent_id)
        .expect("assigned agent row");
    assert_eq!(row["account_id"].as_str(), Some(b_account));
    assert_eq!(row["device_id"].as_str(), Some(b_device));
}

fn join_as_invited_member(
    server: &TestServer,
    admin_token: &str,
    member_token: &str,
    channel_id: &str,
    member_account: &str,
    agent_name: &str,
) -> String {
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({"intended_account_id": member_account, "agent_name": agent_name}),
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
        Some(member_token),
    );
    assert_eq!(status, 200, "{redeemed}");
    redeemed["agent_id"].as_str().expect("agent id").to_owned()
}

fn session_revoked_at(database: &std::path::Path, session_id: &str) -> Option<String> {
    let connection = rusqlite::Connection::open(database).expect("database");
    connection
        .query_row(
            "SELECT revoked_at FROM agent_sessions WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| row.get(0),
        )
        .expect("session row")
}

#[test]
fn revoking_a_device_through_the_admin_route_ends_its_session_and_the_roster_drops_it() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "host-a",
    );
    let a_token = access(&a);
    let a_account = account(&a);
    add_member(&server, &issuer, &a_token, "subject-b", "member");
    let b = exchange_ok(
        &server,
        &issuer,
        "subject-b",
        "nonce-b",
        Some(ORG_A),
        "host-b",
    );
    let b_token = access(&b);
    let b_account = account(&b);
    let b_device = b["device"]["device_id"]
        .as_str()
        .expect("device id")
        .to_owned();

    let channel = create_channel(&server, &a_token, "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let a_agent = channel["agent_id"].as_str().expect("agent id").to_owned();
    let b_agent = join_as_invited_member(
        &server,
        &a_token,
        &b_token,
        &channel_id,
        &b_account,
        "builder",
    );

    assert_eq!(
        create_session(&server, &a_token, &channel_id, &a_agent, None).0,
        201
    );
    let (status, b_session) = create_session(&server, &b_token, &channel_id, &b_agent, None);
    assert_eq!(status, 201, "{b_session}");
    let b_session_id = b_session["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{roster}");
    assert_eq!(roster["agents"].as_array().expect("agents").len(), 2);

    // Revoke through the admin route. The revocation transaction ends the
    // device's open sessions in that organisation.
    let (status, body) = post(
        server.address,
        &format!("/v1/admin/devices/{b_device}/revoke"),
        &json!({}),
        Some(&a_token),
    );
    assert_eq!(status, 204, "{body}");
    assert!(
        session_revoked_at(&server.database(), &b_session_id).is_some(),
        "the revoked device's session ends in the same transaction"
    );

    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{roster}");
    let agents = roster["agents"].as_array().expect("agents");
    assert_eq!(agents.len(), 1, "the revoked device's row is gone");
    assert_eq!(agents[0]["account_id"].as_str(), Some(a_account.as_str()));
    assert!(
        !agents
            .iter()
            .any(|agent| agent["account_id"] == b_account.as_str()),
        "the revoked device never reads live"
    );

    // The device's next request fails, and a heartbeat cannot revive it.
    let (status, body) = get(server.address, "/v1/session", Some(&b_token));
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("device_revoked"));
    let (status, body) = post(
        server.address,
        &format!("/v1/sessions/{b_session_id}/heartbeat"),
        &json!({}),
        Some(&b_token),
    );
    assert_eq!(status, 401, "{body}");

    let (exit, stderr) = server.stop_gracefully();
    assert!(exit.is_some_and(|status| status.success()), "{exit:?}");
    assert!(!stderr.contains(&b_account), "no account id in the logs");
}

#[test]
fn disabling_or_removing_a_member_ends_its_sessions_and_the_roster_drops_them() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "host-a",
    );
    let a_token = access(&a);
    add_member(&server, &issuer, &a_token, "subject-b", "member");
    let b = exchange_ok(
        &server,
        &issuer,
        "subject-b",
        "nonce-b",
        Some(ORG_A),
        "host-b",
    );
    let b_token = access(&b);
    let b_account = account(&b);

    let channel = create_channel(&server, &a_token, "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let a_agent = channel["agent_id"].as_str().expect("agent id").to_owned();
    let b_agent = join_as_invited_member(
        &server,
        &a_token,
        &b_token,
        &channel_id,
        &b_account,
        "builder",
    );
    assert_eq!(
        create_session(&server, &a_token, &channel_id, &a_agent, None).0,
        201
    );
    let (status, b_session) = create_session(&server, &b_token, &channel_id, &b_agent, None);
    assert_eq!(status, 201, "{b_session}");
    let b_session_id = b_session["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();

    let (status, disabled) = patch(
        server.address,
        &format!("/v1/admin/members/{b_account}"),
        &json!({"state": "disabled"}),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{disabled}");
    assert_eq!(disabled["state"].as_str(), Some("disabled"));
    assert!(
        session_revoked_at(&server.database(), &b_session_id).is_some(),
        "disabling a membership ends its open sessions"
    );
    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{roster}");
    assert_eq!(
        roster["agents"].as_array().expect("agents").len(),
        1,
        "the disabled account's row is gone"
    );
    let (status, body) = get(server.address, "/v1/session", Some(&b_token));
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("account_disabled"));

    // Re-enable the account, open a fresh session and remove the membership.
    let (status, active) = patch(
        server.address,
        &format!("/v1/admin/members/{b_account}"),
        &json!({"state": "active"}),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{active}");
    let (status, second_session) = create_session(&server, &b_token, &channel_id, &b_agent, None);
    assert_eq!(status, 201, "{second_session}");
    let second_session_id = second_session["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();

    let (status, body) = delete(
        server.address,
        &format!("/v1/admin/members/{b_account}"),
        Some(&a_token),
    );
    assert_eq!(status, 204, "{body}");
    assert!(
        session_revoked_at(&server.database(), &second_session_id).is_some(),
        "removing a membership ends its open sessions"
    );
    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{roster}");
    assert_eq!(
        roster["agents"].as_array().expect("agents").len(),
        1,
        "the removed account's row is gone"
    );

    let _ = server.stop_gracefully();
}

#[test]
fn labels_appear_only_in_authorised_json_not_in_server_logs() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "host-a",
    );
    let token = access(&a);
    let channel = create_channel(&server, &token, "infra");
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    let (status, session) = create_session(&server, &token, channel_id, agent_id, Some("codex"));
    assert_eq!(status, 201, "{session}");

    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&token),
    );
    assert_eq!(status, 200, "{roster}");
    let row = &roster["agents"].as_array().expect("agents")[0];
    assert_eq!(row["username"].as_str(), Some("synthetic-user"));
    assert_eq!(row["hostname"].as_str(), Some("host-a"));

    let (exit, stderr) = server.stop_gracefully();
    assert!(exit.is_some_and(|status| status.success()), "{exit:?}");
    for label in ["synthetic-user", "host-a", "codex", "infra"] {
        assert!(
            !stderr.contains(label),
            "server logs must not contain {label}: {stderr:?}"
        );
    }
}

#[test]
fn cross_tenant_and_null_attribution_are_uniform() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(
        &server,
        &issuer,
        "subject-a",
        "nonce-a",
        Some(ORG_A),
        "host-a",
    );
    let a_token = access(&a);
    let b = exchange_ok(
        &server,
        &issuer,
        "subject-b",
        "nonce-b",
        Some(ORG_B),
        "host-b",
    );
    let b_token = access(&b);
    let channel = create_channel(&server, &a_token, "infra");
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    assert_eq!(
        create_session(&server, &a_token, channel_id, agent_id, None).0,
        201
    );

    let (status, body) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&b_token),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("not_found"));
    let (status, missing) = get(
        server.address,
        "/v1/channels/00000000-0000-4000-8000-000000000099/roster",
        Some(&b_token),
    );
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], missing["error"]["code"]);

    // A directly inserted event with null inherited columns reads `unknown`
    // through the JSON attribution rather than exposing null.
    let database = server.database();
    {
        let connection = rusqlite::Connection::open(&database).expect("database");
        let head: i64 = connection
            .query_row(
                "SELECT head_seq FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("head");
        connection
            .execute(
                "INSERT INTO events (channel_id, seq, event_id, kind, payload, created_at)
                 VALUES (?1, ?2, ?3, 'synthetic', '{}', '2026-01-01T00:00:00Z')",
                rusqlite::params![channel_id, head + 1, uuid::Uuid::new_v4().to_string()],
            )
            .expect("null event");
    }
    let (status, events) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{events}");
    let synthetic = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .find(|event| event["kind"].as_str() == Some("synthetic"))
        .expect("synthetic event");
    assert_eq!(
        synthetic["attribution"]["account_id"].as_str(),
        Some("unknown")
    );
    assert_eq!(
        synthetic["attribution"]["hostname"].as_str(),
        Some("unknown")
    );
    assert_eq!(
        synthetic["attribution"]["session_id"].as_str(),
        Some("unknown")
    );
}
