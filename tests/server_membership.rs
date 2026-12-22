//! Integration tests for F-021 private invitations and team-open membership
//! against the real `postquay serve` binary. Two synthetic organisations are
//! bootstrapped from configuration and accounts sign in through the in-process
//! OIDC issuer. No real provider, keyring, invitation or identity is used.

mod support;

use rusqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, post, private_tempdir, wait_until_ready,
};

const ORG_A: &str = "11111111-1111-4111-8111-111111111111";
const ORG_B: &str = "22222222-2222-4222-8222-222222222222";
const NAME_A: &str = "Synthetic A";
const NAME_B: &str = "Synthetic B";
const ORIGIN: &str = "https://comms.example.test";

fn start(issuer: &TestIssuer) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG_A,
            name: NAME_A,
            bootstrap_subject: "subject-a",
        },
        OrganisationSeed {
            id: ORG_B,
            name: NAME_B,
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

fn exchange(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    organisation_id: Option<&str>,
    hostname: &str,
) -> (u16, Value) {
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
    post(server.address, "/v1/auth/exchange", &body, None)
}

fn exchange_ok(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    organisation_id: Option<&str>,
    hostname: &str,
) -> Value {
    let (status, body) = exchange(server, issuer, subject, nonce, organisation_id, hostname);
    assert_eq!(status, 200, "exchange failed: {body}");
    body
}

fn access(body: &Value) -> String {
    body["access_token"]
        .as_str()
        .expect("access token")
        .to_owned()
}

fn account(body: &Value) -> String {
    body["account"]["account_id"]
        .as_str()
        .expect("account id")
        .to_owned()
}

/// An org A administrator adds a person by verified identity.
fn add_member(
    server: &TestServer,
    issuer: &TestIssuer,
    admin_token: &str,
    subject: &str,
    role: &str,
) -> String {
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
    body["account_id"].as_str().expect("account").to_owned()
}

fn create_channel(server: &TestServer, token: &str, body: &Value) -> (u16, Value) {
    post(server.address, "/v1/channels", body, Some(token))
}

fn create_invitation(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    intended_account_id: &str,
    agent_name: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({
            "intended_account_id": intended_account_id,
            "agent_name": agent_name,
        }),
        Some(token),
    )
}

fn redeem(server: &TestServer, token: &str, invite_id: &str, secret: &str) -> (u16, Value) {
    post(
        server.address,
        "/v1/invitations/redeem",
        &json!({"invite_id": invite_id, "secret": secret}),
        Some(token),
    )
}

fn preview(server: &TestServer, token: &str, invite_id: &str, secret: &str) -> (u16, Value) {
    post(
        server.address,
        "/v1/join-preview",
        &json!({"invite_id": invite_id, "secret": secret}),
        Some(token),
    )
}

fn split_invite(invite: &str) -> (String, String) {
    let rest = invite.strip_prefix("postquay://").expect("scheme");
    let (origin, rest) = rest.split_once("/join/").expect("join path");
    assert_eq!(origin, ORIGIN);
    let (invite_id, secret) = rest.split_once('#').expect("fragment");
    (invite_id.to_owned(), secret.to_owned())
}

fn head(database: &std::path::Path, channel_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .expect("head")
}

fn max_seq(database: &std::path::Path, channel_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .expect("max seq")
}

fn invitation_row(
    database: &std::path::Path,
    invite_id: &str,
) -> (String, String, Option<String>, Option<String>) {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .query_row(
            "SELECT state, secret_hash, consumed_by_account_id, consumed_agent_id
             FROM invitations WHERE invite_id = ?1",
            params![invite_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("invitation row")
}

fn agent_names(database: &std::path::Path, channel_id: &str) -> Vec<(String, Option<String>)> {
    let connection = rusqlite::Connection::open(database).expect("open database");
    let mut statement = connection
        .prepare(
            "SELECT name, retired_at FROM channel_agent_names WHERE channel_id = ?1 ORDER BY name",
        )
        .expect("prepare");
    statement
        .query_map(params![channel_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("collect")
}

/// A's channel and B's membership: the sprint exit setup (R11).
struct ExitSetup {
    server: TestServer,
    issuer: TestIssuer,
    a_token: String,
    b_token: String,
    channel_id: String,
    agent_id: String,
    invite_id: String,
    secret: String,
}

fn exit_setup() -> ExitSetup {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);
    add_member(&server, &issuer, &a_token, "subject-b2", "member");
    let b = exchange_ok(&server, &issuer, "subject-b2", "nonce-b2", None, "host-b");
    let b_token = access(&b);
    let b_account = account(&b);

    let (status, channel) = create_channel(
        &server,
        &a_token,
        &json!({"name": "pilot", "agent": "infra"}),
    );
    assert_eq!(status, 201, "channel creation failed: {channel}");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();

    let (status, invitation) =
        create_invitation(&server, &a_token, &channel_id, &b_account, "builder");
    assert_eq!(status, 201, "invitation creation failed: {invitation}");
    let invite = invitation["invite"]
        .as_str()
        .expect("invite string")
        .to_owned();
    let (invite_id, secret) = split_invite(&invite);

    ExitSetup {
        server,
        issuer,
        a_token,
        b_token,
        channel_id,
        agent_id,
        invite_id,
        secret,
    }
}

#[test]
fn private_channel_invitation_preview_redeem_and_reads() {
    let setup = exit_setup();
    let server = &setup.server;

    let (status, detail) = get(
        server.address,
        &format!("/v1/channels/{}", setup.channel_id),
        Some(&setup.a_token),
    );
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["visibility"].as_str(), Some("private"));
    assert_eq!(detail["history_policy"].as_str(), Some("from_join"));
    assert_eq!(detail["role"].as_str(), Some("admin"));
    assert_eq!(detail["visible_from_seq"].as_u64(), Some(1));
    assert_eq!(detail["generation"].as_u64(), Some(1));

    // Preview performs no write and reports the sequence the member would see.
    let (status, preview_body) = preview(server, &setup.b_token, &setup.invite_id, &setup.secret);
    assert_eq!(status, 200, "{preview_body}");
    assert_eq!(preview_body["origin"].as_str(), Some(ORIGIN));
    assert_eq!(preview_body["org_id"].as_str(), Some(ORG_A));
    assert_eq!(preview_body["org_name"].as_str(), Some(NAME_A));
    assert_eq!(
        preview_body["channel_id"].as_str(),
        Some(setup.channel_id.as_str())
    );
    assert_eq!(preview_body["channel_name"].as_str(), Some("pilot"));
    assert_eq!(preview_body["offered_agent"].as_str(), Some("builder"));
    assert_eq!(preview_body["history_policy"].as_str(), Some("from_join"));
    // channel_created seq 1, invitation_created seq 2, so the join is seq 3.
    assert_eq!(preview_body["visible_from_seq"].as_u64(), Some(3));
    assert_eq!(head(&server.database(), &setup.channel_id), 2);

    let (status, redeemed) = redeem(server, &setup.b_token, &setup.invite_id, &setup.secret);
    assert_eq!(status, 200, "{redeemed}");
    assert_eq!(
        redeemed["channel_id"].as_str(),
        Some(setup.channel_id.as_str())
    );
    assert_eq!(redeemed["agent"].as_str(), Some("builder"));
    assert_eq!(redeemed["role"].as_str(), Some("member"));
    assert_eq!(redeemed["visible_from_seq"].as_u64(), Some(3));
    assert_eq!(redeemed["replayed"].as_bool(), Some(false));
    assert_eq!(head(&server.database(), &setup.channel_id), 3);
    assert_eq!(
        head(&server.database(), &setup.channel_id),
        max_seq(&server.database(), &setup.channel_id),
        "head equals max(seq) after the mutation"
    );

    let (state, hash, consumed_by, consumed_agent) =
        invitation_row(&server.database(), &setup.invite_id);
    assert_eq!(state, "consumed");
    assert_eq!(hash.len(), 64);
    assert_eq!(
        hash,
        format!("{:x}", Sha256::digest(setup.secret.as_bytes())),
        "only the SHA-256 hex of the secret is stored"
    );
    assert!(consumed_by.is_some());
    assert!(consumed_agent.is_some());

    // Open one session per member; the roster lists sessions, not memberships.
    let (status, session_a) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": setup.channel_id, "agent_id": setup.agent_id}),
        Some(&setup.a_token),
    );
    assert_eq!(status, 201, "{session_a}");
    let (status, session_b) = post(
        server.address,
        "/v1/sessions",
        &json!({
            "channel_id": setup.channel_id,
            "agent_id": redeemed["agent_id"],
        }),
        Some(&setup.b_token),
    );
    assert_eq!(status, 201, "{session_b}");

    // The redeeming member reads the channel, roster and events it may see.
    let (status, detail) = get(
        server.address,
        &format!("/v1/channels/{}", setup.channel_id),
        Some(&setup.b_token),
    );
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["role"].as_str(), Some("member"));
    assert_eq!(detail["visible_from_seq"].as_u64(), Some(3));

    let (status, roster) = get(
        server.address,
        &format!("/v1/channels/{}/roster", setup.channel_id),
        Some(&setup.b_token),
    );
    assert_eq!(status, 200, "{roster}");
    let agents = roster["agents"].as_array().expect("agents");
    assert_eq!(agents.len(), 2);
    let names: Vec<&str> = agents
        .iter()
        .filter_map(|agent| agent["name"].as_str())
        .collect();
    assert!(names.contains(&"infra"));
    assert!(names.contains(&"builder"));

    let (status, events) = get(
        server.address,
        &format!("/v1/channels/{}/events", setup.channel_id),
        Some(&setup.b_token),
    );
    assert_eq!(status, 200, "{events}");
    let events = events["events"].as_array().expect("events");
    assert_eq!(events.len(), 3, "from_join hides pre-join history");
    assert_eq!(events[0]["seq"].as_u64(), Some(3));
    assert_eq!(events[0]["kind"].as_str(), Some("member_joined"));
    assert!(
        events
            .iter()
            .skip(1)
            .all(|event| event["kind"] == "session_started")
    );

    let (status, events) = get(
        server.address,
        &format!("/v1/channels/{}/events", setup.channel_id),
        Some(&setup.a_token),
    );
    assert_eq!(status, 200);
    assert_eq!(events["events"].as_array().expect("events").len(), 5);

    // A lost redeem response can be retried by the same account.
    let head_before_replay = head(&server.database(), &setup.channel_id);
    let (status, replay) = redeem(server, &setup.b_token, &setup.invite_id, &setup.secret);
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["replayed"].as_bool(), Some(true));
    assert_eq!(replay["agent_id"].as_str(), redeemed["agent_id"].as_str());
    assert_eq!(
        head(&server.database(), &setup.channel_id),
        head_before_replay,
        "no second join"
    );

    // Another account cannot reuse the invite.
    add_member(server, &setup.issuer, &setup.a_token, "subject-c", "member");
    let c = exchange_ok(
        server,
        &setup.issuer,
        "subject-c",
        "nonce-c",
        None,
        "host-c",
    );
    let c_token = access(&c);
    let (status, body) = redeem(server, &c_token, &setup.invite_id, &setup.secret);
    assert_eq!(status, 410, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("invite_consumed"));

    // GET /v1/channels lists only the caller's memberships.
    let (status, listed) = get(server.address, "/v1/channels", Some(&setup.b_token));
    assert_eq!(status, 200, "{listed}");
    let channels = listed["channels"].as_array().expect("channels");
    assert_eq!(channels.len(), 1);
    assert_eq!(
        channels[0]["channel_id"].as_str(),
        Some(setup.channel_id.as_str())
    );
    assert_eq!(channels[0]["role"].as_str(), Some("member"));

    let _ = setup.server.stop_gracefully();
}

#[test]
fn a_wrong_account_is_refused_without_consuming_the_invite() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);
    add_member(&server, &issuer, &a_token, "subject-b2", "member");
    add_member(&server, &issuer, &a_token, "subject-c", "member");
    let b = exchange_ok(&server, &issuer, "subject-b2", "nonce-b2", None, "host-b");
    let c = exchange_ok(&server, &issuer, "subject-c", "nonce-c", None, "host-c");
    let b_token = access(&b);
    let c_token = access(&c);
    let b_account = account(&b);

    let (_, channel) = create_channel(
        &server,
        &a_token,
        &json!({"name": "pilot", "agent": "infra"}),
    );
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let (status, invitation) =
        create_invitation(&server, &a_token, &channel_id, &b_account, "builder");
    assert_eq!(status, 201);
    let (invite_id, secret) = split_invite(invitation["invite"].as_str().expect("invite"));

    let (status, body) = preview(&server, &c_token, &invite_id, &secret);
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("invite_wrong_account"));
    let (status, body) = redeem(&server, &c_token, &invite_id, &secret);
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("invite_wrong_account"));
    assert_eq!(
        invitation_row(&server.database(), &invite_id).0,
        "pending",
        "the wrong account leaves the invite pending"
    );
    assert_eq!(
        head(&server.database(), &channel_id),
        2,
        "no write happened"
    );

    // The intended account can still redeem.
    let (status, redeemed) = redeem(&server, &b_token, &invite_id, &secret);
    assert_eq!(status, 200, "{redeemed}");
    assert_eq!(redeemed["agent"].as_str(), Some("builder"));

    let _ = server.stop_gracefully();
}

#[test]
fn team_open_join_is_idempotent_and_private_channels_refuse() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);
    add_member(&server, &issuer, &a_token, "subject-b2", "member");
    add_member(&server, &issuer, &a_token, "subject-c", "member");
    let b = exchange_ok(&server, &issuer, "subject-b2", "nonce-b2", None, "host-b");
    let c = exchange_ok(&server, &issuer, "subject-c", "nonce-c", None, "host-c");
    let b_token = access(&b);
    let c_token = access(&c);

    let (status, open) = create_channel(
        &server,
        &a_token,
        &json!({"name": "open-team", "agent": "infra", "visibility": "team_open"}),
    );
    assert_eq!(status, 201, "{open}");
    let open_id = open["channel_id"].as_str().expect("channel id").to_owned();

    let (status, joined) = post(
        server.address,
        &format!("/v1/channels/{open_id}/join"),
        &json!({"agent_name": "builder"}),
        Some(&b_token),
    );
    assert_eq!(status, 201, "{joined}");
    assert_eq!(joined["agent"].as_str(), Some("builder"));
    assert_eq!(joined["role"].as_str(), Some("member"));
    assert_eq!(joined["visible_from_seq"].as_u64(), Some(2));
    assert_eq!(head(&server.database(), &open_id), 2);

    // Repeating the same account/agent is an idempotent 200.
    let (status, replay) = post(
        server.address,
        &format!("/v1/channels/{open_id}/join"),
        &json!({"agent_name": "builder"}),
        Some(&b_token),
    );
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["replayed"].as_bool(), Some(true));
    assert_eq!(head(&server.database(), &open_id), 2);

    // A second name for the same account is refused.
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{open_id}/join"),
        &json!({"agent_name": "second"}),
        Some(&b_token),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("agent_name_taken"));

    // A name already in the channel is refused, including for another account.
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{open_id}/join"),
        &json!({"agent_name": "infra"}),
        Some(&c_token),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("agent_name_taken"));

    // A private channel refuses a direct join.
    let (_, private) = create_channel(
        &server,
        &a_token,
        &json!({"name": "pilot", "agent": "infra"}),
    );
    let private_id = private["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{private_id}/join"),
        &json!({"agent_name": "builder"}),
        Some(&c_token),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("channel_not_open"));

    let _ = server.stop_gracefully();
}

#[test]
fn duplicate_names_have_exactly_one_winner() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);
    add_member(&server, &issuer, &a_token, "subject-b2", "member");
    add_member(&server, &issuer, &a_token, "subject-c", "member");
    let b = exchange_ok(&server, &issuer, "subject-b2", "nonce-b2", None, "host-b");
    let c = exchange_ok(&server, &issuer, "subject-c", "nonce-c", None, "host-c");
    let b_token = access(&b);
    let c_token = access(&c);
    let address = server.address;

    // Two concurrent channel creations with the same (org, name).
    let first = {
        let token = a_token.clone();
        std::thread::spawn(move || {
            post(
                address,
                "/v1/channels",
                &json!({"name": "race", "agent": "infra"}),
                Some(&token),
            )
        })
    };
    let second = {
        let token = b_token.clone();
        std::thread::spawn(move || {
            post(
                address,
                "/v1/channels",
                &json!({"name": "race", "agent": "builder"}),
                Some(&token),
            )
        })
    };
    let first = first.join().expect("thread");
    let second = second.join().expect("thread");
    let mut statuses = [first.0, second.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 409], "{first:?} {second:?}");
    let loser = if first.0 == 409 { &first.1 } else { &second.1 };
    assert_eq!(loser["error"]["code"].as_str(), Some("channel_exists"));

    // Two concurrent team-open joins with one name.
    let (_, open) = create_channel(
        &server,
        &a_token,
        &json!({"name": "open-race", "agent": "infra", "visibility": "team_open"}),
    );
    let open_id = open["channel_id"].as_str().expect("channel id").to_owned();
    let first = {
        let token = b_token.clone();
        let path = format!("/v1/channels/{open_id}/join");
        std::thread::spawn(move || {
            post(
                address,
                &path,
                &json!({"agent_name": "racer"}),
                Some(&token),
            )
        })
    };
    let second = {
        let token = c_token.clone();
        let path = format!("/v1/channels/{open_id}/join");
        std::thread::spawn(move || {
            post(
                address,
                &path,
                &json!({"agent_name": "racer"}),
                Some(&token),
            )
        })
    };
    let first = first.join().expect("thread");
    let second = second.join().expect("thread");
    let mut statuses = [first.0, second.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 409], "{first:?} {second:?}");
    let loser = if first.0 == 409 { &first.1 } else { &second.1 };
    assert_eq!(loser["error"]["code"].as_str(), Some("agent_name_taken"));

    // Two concurrent reservations of one name for different accounts.
    let (_, private) = create_channel(
        &server,
        &a_token,
        &json!({"name": "reserve", "agent": "infra"}),
    );
    let private_id = private["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let b_account = account(&b);
    let c_account = account(&c);
    let first = {
        let token = a_token.clone();
        let path = format!("/v1/channels/{private_id}/invitations");
        let intended = b_account.clone();
        std::thread::spawn(move || {
            post(
                address,
                &path,
                &json!({"intended_account_id": intended, "agent_name": "shared"}),
                Some(&token),
            )
        })
    };
    let second = {
        let token = a_token.clone();
        let path = format!("/v1/channels/{private_id}/invitations");
        let intended = c_account.clone();
        std::thread::spawn(move || {
            post(
                address,
                &path,
                &json!({"intended_account_id": intended, "agent_name": "shared"}),
                Some(&token),
            )
        })
    };
    let first = first.join().expect("thread");
    let second = second.join().expect("thread");
    let mut statuses = [first.0, second.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 409], "{first:?} {second:?}");
    let loser = if first.0 == 409 { &first.1 } else { &second.1 };
    assert_eq!(loser["error"]["code"].as_str(), Some("invite_exists"));

    let _ = server.stop_gracefully();
}

#[test]
fn cross_tenant_lookups_are_uniform_404_and_the_exit_scenario_holds() {
    let setup = exit_setup();
    let server = &setup.server;

    // B previews and redeems, then reads the channel, roster and events.
    let (status, _) = preview(server, &setup.b_token, &setup.invite_id, &setup.secret);
    assert_eq!(status, 200);
    let (status, redeemed) = redeem(server, &setup.b_token, &setup.invite_id, &setup.secret);
    assert_eq!(status, 200, "{redeemed}");
    for path in [
        format!("/v1/channels/{}", setup.channel_id),
        format!("/v1/channels/{}/roster", setup.channel_id),
        format!("/v1/channels/{}/events", setup.channel_id),
    ] {
        let (status, body) = get(server.address, &path, Some(&setup.b_token));
        assert_eq!(status, 200, "B must read {path}: {body}");
    }

    // An account in the other organisation gets the same 404 as a random ID.
    let d = exchange_ok(
        server,
        &setup.issuer,
        "subject-b",
        "nonce-d",
        None,
        "host-d",
    );
    let d_token = access(&d);
    let random = "00000000-0000-4000-8000-0000000000aa";
    for (real, missing) in [
        (
            format!("/v1/channels/{}", setup.channel_id),
            format!("/v1/channels/{random}"),
        ),
        (
            format!("/v1/channels/{}/roster", setup.channel_id),
            format!("/v1/channels/{random}/roster"),
        ),
        (
            format!("/v1/channels/{}/invitations", setup.channel_id),
            format!("/v1/channels/{random}/invitations"),
        ),
        (
            format!("/v1/channels/{}/events", setup.channel_id),
            format!("/v1/channels/{random}/events"),
        ),
    ] {
        let (status, cross) = get(server.address, &real, Some(&d_token));
        assert_eq!(status, 404, "{real}: {cross}");
        assert_eq!(cross["error"]["code"].as_str(), Some("not_found"));
        let (status, missing_body) = get(server.address, &missing, Some(&d_token));
        assert_eq!(status, 404);
        assert_eq!(
            serde_json::to_string(&cross).expect("cross"),
            serde_json::to_string(&missing_body).expect("missing"),
            "the cross-tenant body is byte-identical to a random ID"
        );
    }

    // The other organisation cannot create an invitation in A's channel.
    let d_account = account(&d);
    let (status, body) =
        create_invitation(server, &d_token, &setup.channel_id, &d_account, "intruder");
    assert_eq!(status, 404, "{body}");

    // GET /v1/channels never lists another organisation's channel.
    let (status, listed) = get(server.address, "/v1/channels", Some(&d_token));
    assert_eq!(status, 200, "{listed}");
    assert!(
        listed["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .all(|channel| channel["channel_id"].as_str() != Some(setup.channel_id.as_str())),
        "another organisation's channel is not listed"
    );

    // The same account that administers A's channel also belongs to B. A token
    // pinned to B must not read A's channel through that membership.
    let (status, added) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "issuer": setup.issuer.issuer(),
            "subject": "subject-a",
        }),
        Some(&d_token),
    );
    assert_eq!(status, 201, "add A's account to B: {added}");
    let a_in_b = exchange_ok(
        server,
        &setup.issuer,
        "subject-a",
        "nonce-a-b",
        Some(ORG_B),
        "host-a-b",
    );
    let a_in_b_token = access(&a_in_b);
    for path in [
        format!("/v1/channels/{}", setup.channel_id),
        format!("/v1/channels/{}/roster", setup.channel_id),
        format!("/v1/channels/{}/invitations", setup.channel_id),
        format!("/v1/channels/{}/events", setup.channel_id),
    ] {
        let (status, body) = get(server.address, &path, Some(&a_in_b_token));
        assert_eq!(status, 404, "B token must not read {path}: {body}");
        assert_eq!(body["error"]["code"].as_str(), Some("not_found"));
    }
    let (status, listed) = get(server.address, "/v1/channels", Some(&a_in_b_token));
    assert_eq!(status, 200, "{listed}");
    assert!(
        listed["channels"].as_array().expect("channels").is_empty(),
        "B lists none of A's channels for the same account"
    );

    // No file endpoint exists in S03, so a different organisation can reach no
    // file: the route is simply absent.
    let (status, _) = get(
        server.address,
        &format!("/v1/channels/{}/files", setup.channel_id),
        Some(&d_token),
    );
    assert_eq!(status, 404, "no file endpoint exists in S03");

    let _ = setup.server.stop_gracefully();
}

#[test]
fn operation_ids_replay_and_conflict() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);

    let body = json!({"name": "idempotent", "agent": "infra", "operation_id": "create-1"});
    let (status, first) = create_channel(&server, &a_token, &body);
    assert_eq!(status, 201, "{first}");
    let channel_id = first["channel_id"].as_str().expect("channel id").to_owned();

    let (status, replay) = create_channel(&server, &a_token, &body);
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(replay["replayed"].as_bool(), Some(true));

    let (status, body) = create_channel(
        &server,
        &a_token,
        &json!({"name": "idempotent", "agent": "other", "operation_id": "create-1"}),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operation_conflict"));

    let _ = server.stop_gracefully();
}

#[test]
fn channels_and_retired_names_survive_a_restart() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);
    add_member(&server, &issuer, &a_token, "subject-b2", "member");
    let b = exchange_ok(&server, &issuer, "subject-b2", "nonce-b2", None, "host-b");
    let b_token = access(&b);
    let b_account = account(&b);

    let (_, channel) = create_channel(
        &server,
        &a_token,
        &json!({"name": "pilot", "agent": "infra"}),
    );
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let (status, invitation) =
        create_invitation(&server, &a_token, &channel_id, &b_account, "builder");
    assert_eq!(status, 201);
    let (invite_id, secret) = split_invite(invitation["invite"].as_str().expect("invite"));
    let (status, _) = redeem(&server, &b_token, &invite_id, &secret);
    assert_eq!(status, 200);

    // Retire the name in the database, then restart: the name stays reserved.
    let (status, stderr, directory) = server.stop_keep_directory();
    #[cfg(unix)]
    {
        let status = status.expect("server exited");
        assert_eq!(status.code(), Some(0), "clean exit: {stderr}");
    }
    #[cfg(not(unix))]
    {
        let _ = (status, stderr);
    }
    {
        let connection =
            rusqlite::Connection::open(directory.path().join("server.sqlite3")).expect("open");
        connection
            .execute(
                "UPDATE channel_agent_names SET retired_at = '2026-01-01T00:00:00Z'
                 WHERE channel_id = ?1 AND name = 'builder'",
                params![channel_id],
            )
            .expect("retire the name");
    }
    let config = directory.path().join("server.toml");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);

    let (status, listed) = get(server.address, "/v1/channels", Some(&b_token));
    assert_eq!(status, 200, "credentials and membership survive: {listed}");
    assert_eq!(listed["channels"].as_array().expect("channels").len(), 1);
    assert_eq!(
        listed["channels"][0]["channel_id"].as_str(),
        Some(channel_id.as_str())
    );
    assert_eq!(head(&server.database(), &channel_id), 3);

    // A retired name cannot be reserved again.
    add_member(&server, &issuer, &a_token, "subject-c", "member");
    let c = exchange_ok(&server, &issuer, "subject-c", "nonce-c", None, "host-c");
    let c_account = account(&c);
    let (status, body) = create_invitation(&server, &a_token, &channel_id, &c_account, "builder");
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("agent_name_taken"));
    let names = agent_names(&server.database(), &channel_id);
    assert!(
        names
            .iter()
            .any(|(name, retired)| name == "builder" && retired.is_some()),
        "the retired name row is retained: {names:?}"
    );

    let _ = server.stop_gracefully();
}

#[test]
fn invitation_secrets_never_appear_in_logs_or_the_database() {
    let setup = exit_setup();
    let server = setup.server;
    let secret = setup.secret.clone();

    // The administrator listing never returns the secret or its hash.
    let (status, listed) = get(
        server.address,
        &format!("/v1/channels/{}/invitations", setup.channel_id),
        Some(&setup.a_token),
    );
    assert_eq!(status, 200, "{listed}");
    let text = serde_json::to_string(&listed).expect("json");
    assert!(
        !text.contains(&secret),
        "the listing never returns the secret"
    );
    assert_eq!(listed["invitations"][0]["state"].as_str(), Some("pending"));
    assert!(listed["invitations"][0].get("secret").is_none());
    assert!(listed["invitations"][0].get("secret_hash").is_none());

    let (status, stderr, directory) = server.stop_keep_directory();
    #[cfg(unix)]
    {
        let status = status.expect("server exited");
        assert_eq!(status.code(), Some(0), "clean exit: {stderr}");
    }
    #[cfg(not(unix))]
    {
        let _ = status;
    }
    assert!(
        !stderr.contains(&secret),
        "logs never carry the invite secret"
    );

    let database = directory.path().join("server.sqlite3");
    let database_text =
        String::from_utf8_lossy(&std::fs::read(&database).expect("read")).into_owned();
    let wal_text = std::fs::read(std::path::PathBuf::from(format!(
        "{}-wal",
        database.display()
    )))
    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    .unwrap_or_default();
    assert!(
        !database_text.contains(&secret),
        "the database stores only the hash"
    );
    assert!(!wal_text.contains(&secret), "the WAL stores only the hash");

    let connection = rusqlite::Connection::open(&database).expect("open database");
    let payloads: String = connection
        .query_row(
            "SELECT group_concat(payload) FROM events WHERE channel_id = ?1",
            params![setup.channel_id],
            |row| row.get(0),
        )
        .expect("payloads");
    assert!(!payloads.contains(&secret), "events never carry the secret");
    assert!(!payloads.contains("secret"), "events carry no secret field");
}
