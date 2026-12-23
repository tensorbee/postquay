//! F-033 server claim, lease, fencing, effect and shared-receipt integration
//! tests.
//!
//! Synthetic accounts, devices and an in-process OIDC issuer only. No real
//! identity provider, channel or external effect is contacted.

mod support;

use serde_json::{Value, json};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, post, private_tempdir, wait_until_ready,
};

const ORG: &str = "44444444-4444-4444-8444-444444444444";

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

#[allow(clippy::too_many_arguments)] // The fixture names each identity explicitly.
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

fn question_body(
    message_id: &str,
    operation_id: &str,
    session_id: &str,
    recipient: Option<&str>,
) -> Value {
    let mut body = json!({
        "message_id": message_id,
        "operation_id": operation_id,
        "generation": 1,
        "session_id": session_id,
        "kind": "question",
        "subject": "deploy",
        "body": "Can you deploy?",
    });
    if let Some(recipient) = recipient {
        body["recipient"] = json!(recipient);
    }
    body
}

fn claim(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    message_id: &str,
    body: &Value,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages/{message_id}/claim"),
        body,
        Some(token),
    )
}

fn lease_action(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    lease_id: &str,
    action: &str,
    body: &Value,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/leases/{lease_id}/{action}"),
        body,
        Some(token),
    )
}

fn record_effect(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    lease_id: &str,
    body: &Value,
) -> (u16, Value) {
    lease_action(server, token, channel_id, lease_id, "effects", body)
}

fn resolve_effect(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    effect_id: &str,
    body: &Value,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/effects/{effect_id}/resolve"),
        body,
        Some(token),
    )
}

struct World {
    issuer: TestIssuer,
    server: TestServer,
    admin_token: String,
    admin_agent: String,
    admin_session: String,
    member_token: String,
    member_token_b: String,
    member_account: String,
    member_agent: String,
    member_session: String,
    member_session_b: String,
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
        "host-b1",
    );
    let member_b = exchange(&server, &issuer, "subject-b", "nonce-b2", "host-b2");
    let member_token_b = access(&member_b);
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);
    let member_session_b = create_session(&server, &member_token_b, &channel_id, &member_agent);

    World {
        issuer,
        server,
        admin_token,
        admin_agent,
        admin_session,
        member_token,
        member_token_b,
        member_account,
        member_agent,
        member_session,
        member_session_b,
        channel_id,
    }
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

#[test]
fn race_two_devices_reject_superseded_replies_and_hold_uncertain_effects() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // Publish a question addressed to the member.
    let message_id = uuid::Uuid::new_v4().to_string();
    let question_op = uuid::Uuid::new_v4().to_string();
    let body = question_body(
        &message_id,
        &question_op,
        &world.admin_session,
        Some("builder"),
    );
    let (status, published) = publish(server, &world.admin_token, channel_id, &body);
    assert_eq!(status, 201, "{published}");
    let generation = 1i64;

    // Two open sessions on two devices race for the same message.
    let first_op = uuid::Uuid::new_v4().to_string();
    let second_op = uuid::Uuid::new_v4().to_string();
    let (status_a, first) = claim(
        server,
        &world.member_token,
        channel_id,
        &message_id,
        &json!({
            "operation_id": first_op,
            "session_id": world.member_session,
            "generation": generation,
        }),
    );
    let (status_b, second) = claim(
        server,
        &world.member_token_b,
        channel_id,
        &message_id,
        &json!({
            "operation_id": second_op,
            "session_id": world.member_session_b,
            "generation": generation,
        }),
    );
    let (winner_status, winner, winner_token, winner_session, loser_token, loser_session) =
        if status_a == 201 {
            (
                status_a,
                first.clone(),
                &world.member_token,
                &world.member_session,
                &world.member_token_b,
                &world.member_session_b,
            )
        } else {
            (
                status_b,
                second.clone(),
                &world.member_token_b,
                &world.member_session_b,
                &world.member_token,
                &world.member_session,
            )
        };
    assert_eq!(winner_status, 201, "exactly one device wins");
    assert_eq!(winner["fencing"].as_i64(), Some(1));
    let loser = if status_a == 201 { &second } else { &first };
    assert_eq!(
        if status_a == 201 { status_b } else { status_a },
        409,
        "the losing device is refused"
    );
    assert_eq!(loser["error"]["code"].as_str(), Some("claim_held"));
    assert_eq!(
        loser["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    assert_eq!(loser["expires_at"].as_str(), winner["expires_at"].as_str());
    assert_eq!(count(server, "claims", channel_id), 1);
    let fencing: i64 = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT last_fencing FROM claim_fencing_counters
             WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![channel_id, message_id],
            |row| row.get(0),
        )
        .expect("fencing");
    assert_eq!(
        fencing, 1,
        "the losing racer never consumes a fencing number"
    );

    let lease_id = winner["lease_id"].as_str().expect("lease id").to_owned();
    let fencing = winner["fencing"].as_i64().expect("fencing");

    // The loser names the winner's fencing from the wrong device.
    let loser_answer = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": generation,
        "session_id": loser_session,
        "kind": "answer",
        "reply_to": message_id,
        "body": "Deployed.",
        "lease_id": lease_id,
        "fencing": fencing,
    });
    let (status, refused) = publish(server, loser_token, channel_id, &loser_answer);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("lease_superseded"));

    // The winner names its lease and succeeds.
    let winner_answer = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": generation,
        "session_id": winner_session,
        "kind": "answer",
        "reply_to": message_id,
        "body": "Deployed.",
        "lease_id": lease_id,
        "fencing": fencing,
    });
    let (status, answered) = publish(server, winner_token, channel_id, &winner_answer);
    assert_eq!(status, 201, "{answered}");

    // A clarification from the requester without a lease is refused because the
    // winner holds the thread's work.
    let blocked = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": generation,
        "session_id": world.admin_session,
        "kind": "clarification",
        "reply_to": message_id,
        "body": "Which environment?",
    });
    let (status, held) = publish(server, &world.admin_token, channel_id, &blocked);
    assert_eq!(status, 409, "{held}");
    assert_eq!(held["error"]["code"].as_str(), Some("claim_held"));
    assert_eq!(
        held["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );

    // The winner posts a later clarification in the claimed thread.
    let later = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": generation,
        "session_id": winner_session,
        "kind": "clarification",
        "reply_to": message_id,
        "body": "Staging.",
    });
    let (status, clarification) = publish(server, winner_token, channel_id, &later);
    assert_eq!(status, 201, "{clarification}");
    let clarification_id = clarification["message_id"].as_str().expect("clarification");

    // A reply to the later clarification still cannot bypass the root claim.
    let bypass = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": generation,
        "session_id": world.admin_session,
        "kind": "clarification",
        "reply_to": clarification_id,
        "body": "Then staging.",
    });
    let (status, refused) = publish(server, &world.admin_token, channel_id, &bypass);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("claim_held"));
    assert_eq!(
        refused["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );

    // Effects move forward only. An unresolved uncertain effect holds the work.
    let effect_id = uuid::Uuid::new_v4().to_string();
    for phase in ["intent", "started", "uncertain"] {
        let (status, recorded) = record_effect(
            server,
            winner_token,
            channel_id,
            &lease_id,
            &json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "session_id": winner_session,
                "fencing": fencing,
                "effect_id": effect_id,
                "effect_ref": "deploy-1234",
                "phase": phase,
            }),
        );
        assert_eq!(status, 201, "{phase}: {recorded}");
        assert_eq!(recorded["phase"].as_str(), Some(phase));
    }

    let (status, released) = lease_action(
        server,
        winner_token,
        channel_id,
        &lease_id,
        "release",
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": winner_session,
            "fencing": fencing,
        }),
    );
    assert_eq!(status, 200, "{released}");
    assert_eq!(released["state"].as_str(), Some("released"));

    let (status, blocked_claim) = claim(
        server,
        &world.member_token,
        channel_id,
        &message_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "generation": generation,
        }),
    );
    assert_eq!(status, 409, "{blocked_claim}");
    assert_eq!(
        blocked_claim["error"]["code"].as_str(),
        Some("effect_uncertain")
    );
    assert_eq!(
        blocked_claim["effect_id"].as_str(),
        Some(effect_id.as_str())
    );
    assert_eq!(blocked_claim["effect_ref"].as_str(), Some("deploy-1234"));

    // The channel admin resolves the uncertain effect.
    let (status, resolved) = resolve_effect(
        server,
        &world.admin_token,
        channel_id,
        &effect_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "resolution": "not_started",
        }),
    );
    assert_eq!(status, 200, "{resolved}");
    assert_eq!(resolved["resolution"].as_str(), Some("not_started"));

    let (status, second_lease) = claim(
        server,
        &world.member_token,
        channel_id,
        &message_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "generation": generation,
        }),
    );
    assert_eq!(status, 201, "{second_lease}");
    assert_eq!(second_lease["fencing"].as_i64(), Some(2));
    assert_eq!(count(server, "claims", channel_id), 2);
}

#[test]
fn a_released_started_effect_holds_and_a_no_lease_reply_needs_the_holding_session() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    let message_id = uuid::Uuid::new_v4().to_string();
    let body = question_body(
        &message_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.admin_session,
        Some("builder"),
    );
    let (status, published) = publish(server, &world.admin_token, channel_id, &body);
    assert_eq!(status, 201, "{published}");
    let generation = 1i64;

    let (status, granted) = claim(
        server,
        &world.member_token,
        channel_id,
        &message_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "generation": generation,
        }),
    );
    assert_eq!(status, 201, "{granted}");
    let lease_id = granted["lease_id"].as_str().expect("lease").to_owned();
    let fencing = granted["fencing"].as_i64().expect("fencing");

    let effect_id = uuid::Uuid::new_v4().to_string();
    for phase in ["intent", "started"] {
        let (status, recorded) = record_effect(
            server,
            &world.member_token,
            channel_id,
            &lease_id,
            &json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "session_id": world.member_session,
                "fencing": fencing,
                "effect_id": effect_id,
                "effect_ref": "job-77",
                "phase": phase,
            }),
        );
        assert_eq!(status, 201, "{phase}: {recorded}");
    }

    // The holder's agent on another device cannot bypass the claim by omitting
    // the lease (one active handler per addressed message across devices).
    let answer = |session_id: &str| {
        json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": generation,
            "session_id": session_id,
            "kind": "answer",
            "reply_to": message_id,
            "body": "Deployed.",
        })
    };
    let (status, bypass) = publish(
        server,
        &world.member_token_b,
        channel_id,
        &answer(&world.member_session_b),
    );
    assert_eq!(status, 409, "{bypass}");
    assert_eq!(bypass["error"]["code"].as_str(), Some("claim_held"));
    assert_eq!(
        bypass["holder_agent_id"].as_str(),
        Some(world.member_agent.as_str())
    );
    let (status, accepted) = publish(
        server,
        &world.member_token,
        channel_id,
        &answer(&world.member_session),
    );
    assert_eq!(status, 201, "{accepted}");

    // Releasing the lease promotes the started effect to uncertain in the same
    // transaction, so the next holder is refused even though the old holder
    // never reported it.
    let (status, released) = lease_action(
        server,
        &world.member_token,
        channel_id,
        &lease_id,
        "release",
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "fencing": fencing,
        }),
    );
    assert_eq!(status, 200, "{released}");
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let phase: String = connection
        .query_row(
            "SELECT phase FROM claim_effects WHERE channel_id = ?1 AND effect_id = ?2",
            rusqlite::params![channel_id, effect_id],
            |row| row.get(0),
        )
        .expect("effect phase");
    assert_eq!(phase, "uncertain");

    let (status, held) = claim(
        server,
        &world.member_token_b,
        channel_id,
        &message_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session_b,
            "generation": generation,
        }),
    );
    assert_eq!(status, 409, "{held}");
    assert_eq!(held["error"]["code"].as_str(), Some("effect_uncertain"));
    assert_eq!(held["effect_id"].as_str(), Some(effect_id.as_str()));

    let (status, resolved) = resolve_effect(
        server,
        &world.admin_token,
        channel_id,
        &effect_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "resolution": "not_started",
        }),
    );
    assert_eq!(status, 200, "{resolved}");
    let (status, second) = claim(
        server,
        &world.member_token_b,
        channel_id,
        &message_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session_b,
            "generation": generation,
        }),
    );
    assert_eq!(status, 201, "{second}");
    assert_eq!(second["fencing"].as_i64(), Some(2));
}

#[test]
fn entitlement_visibility_replay_and_operation_conflict() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // A broadcast question with no recipient: any active member except the
    // requester may claim.
    let message_id = uuid::Uuid::new_v4().to_string();
    let body = question_body(
        &message_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.admin_session,
        None,
    );
    let (status, published) = publish(server, &world.admin_token, channel_id, &body);
    assert_eq!(status, 201, "{published}");
    let generation = 1i64;

    let (status, forbidden) = claim(
        server,
        &world.admin_token,
        channel_id,
        &message_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.admin_session,
            "generation": generation,
        }),
    );
    assert_eq!(status, 403, "{forbidden}");
    assert_eq!(forbidden["error"]["code"].as_str(), Some("forbidden"));

    let operation_id = uuid::Uuid::new_v4().to_string();
    let request = json!({
        "operation_id": operation_id,
        "session_id": world.member_session,
        "generation": generation,
    });
    let (status, granted) = claim(
        server,
        &world.member_token,
        channel_id,
        &message_id,
        &request,
    );
    assert_eq!(status, 201, "{granted}");
    let lease_id = granted["lease_id"].as_str().expect("lease").to_owned();

    // The identical operation replays with the same lease.
    let (status, replay) = claim(
        server,
        &world.member_token,
        channel_id,
        &message_id,
        &request,
    );
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["lease_id"].as_str(), Some(lease_id.as_str()));
    assert_eq!(replay["replayed"].as_bool(), Some(true));

    // A changed payload on the same operation ID conflicts and writes nothing.
    // The second message is a valid target, but the stored digest names the
    // first message, so the lookup is authoritative before any entitlement.
    let hidden_message = uuid::Uuid::new_v4().to_string();
    let (status, hidden) = publish(
        server,
        &world.admin_token,
        channel_id,
        &question_body(
            &hidden_message,
            &uuid::Uuid::new_v4().to_string(),
            &world.admin_session,
            Some("builder"),
        ),
    );
    assert_eq!(status, 201, "{hidden}");
    let (status, conflict) = claim(
        server,
        &world.member_token,
        channel_id,
        &hidden_message,
        &request,
    );
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"].as_str(),
        Some("operation_conflict")
    );

    // A message below the caller's visible_from_seq is the uniform 404.
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let visible_after: i64 = connection
        .query_row(
            "SELECT max(seq) + 1 FROM events WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("visible boundary");
    connection
        .execute(
            "UPDATE channel_memberships SET visible_from_seq = ?1
             WHERE channel_id = ?2 AND agent_id = ?3",
            rusqlite::params![visible_after, channel_id, world.member_agent],
        )
        .expect("hide history");
    let (status, missing) = claim(
        server,
        &world.member_token,
        channel_id,
        &hidden_message,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "generation": generation,
        }),
    );
    assert_eq!(status, 404, "{missing}");
    assert_eq!(missing["error"]["code"].as_str(), Some("not_found"));

    // The claim operation is readable by the acting account only, and the
    // operation lookup adds `kind` for a shared mutation receipt.
    let (status, receipt) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["kind"].as_str(), Some("claim"));
    assert_eq!(
        receipt["result"]["lease_id"].as_str(),
        Some(lease_id.as_str())
    );
    let (status, other) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&world.admin_token),
    );
    assert_eq!(status, 404, "{other}");
}

#[test]
fn effect_validation_authority_and_operator_receipts() {
    let world = world();
    let server = &world.server;
    let channel_id = &world.channel_id;

    // A third member who records nothing and is not an admin.
    let (carol_token, _carol_account, carol_agent) = join(
        &world.server,
        &world.issuer,
        &world.admin_token,
        channel_id,
        "subject-c",
        "carol",
        "nonce-c",
        "host-c",
    );
    let carol_session = create_session(server, &carol_token, channel_id, &carol_agent);

    let message_id = uuid::Uuid::new_v4().to_string();
    let body = question_body(
        &message_id,
        &uuid::Uuid::new_v4().to_string(),
        &world.admin_session,
        Some("builder"),
    );
    let (status, published) = publish(server, &world.admin_token, channel_id, &body);
    assert_eq!(status, 201, "{published}");
    let generation = 1i64;

    let (status, granted) = claim(
        server,
        &world.member_token,
        channel_id,
        &message_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "generation": generation,
        }),
    );
    assert_eq!(status, 201, "{granted}");
    let lease_id = granted["lease_id"].as_str().expect("lease").to_owned();
    let fencing = granted["fencing"].as_i64().expect("fencing");
    let effect_id = uuid::Uuid::new_v4().to_string();

    // The effects route requires session_id and fencing (S6-R5).
    let (status, invalid) = record_effect(
        server,
        &world.member_token,
        channel_id,
        &lease_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "effect_id": effect_id,
            "effect_ref": "job-1",
            "phase": "intent",
        }),
    );
    assert_eq!(status, 400, "{invalid}");
    assert_eq!(invalid["error"]["code"].as_str(), Some("invalid_payload"));

    // A stale fencing is superseded before any write.
    let (status, stale) = record_effect(
        server,
        &world.member_token,
        channel_id,
        &lease_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": world.member_session,
            "fencing": fencing + 1,
            "effect_id": effect_id,
            "effect_ref": "job-1",
            "phase": "intent",
        }),
    );
    assert_eq!(status, 409, "{stale}");
    assert_eq!(stale["error"]["code"].as_str(), Some("lease_superseded"));

    // A closed session cannot record an effect.
    let closed = world.member_session_b.clone();
    let (status, ended) = support::server::delete(
        server.address,
        &format!("/v1/sessions/{closed}"),
        Some(&world.member_token_b),
    );
    assert_eq!(status, 200, "{ended}");
    let (status, closed_error) = record_effect(
        server,
        &world.member_token,
        channel_id,
        &lease_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": closed,
            "fencing": fencing,
            "effect_id": uuid::Uuid::new_v4().to_string(),
            "effect_ref": "job-2",
            "phase": "intent",
        }),
    );
    assert_eq!(status, 409, "{closed_error}");
    assert_eq!(
        closed_error["error"]["code"].as_str(),
        Some("session_closed")
    );

    // Record an uncertain effect with the live session.
    for phase in ["intent", "started", "uncertain"] {
        let (status, recorded) = record_effect(
            server,
            &world.member_token,
            channel_id,
            &lease_id,
            &json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "session_id": world.member_session,
                "fencing": fencing,
                "effect_id": effect_id,
                "effect_ref": "job-1",
                "phase": phase,
            }),
        );
        assert_eq!(status, 201, "{phase}: {recorded}");
    }

    // A non-recording member cannot resolve; the channel admin can.
    let (status, forbidden) = resolve_effect(
        server,
        &carol_token,
        channel_id,
        &effect_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "resolution": "not_started",
        }),
    );
    assert_eq!(status, 403, "{forbidden}");
    assert_eq!(forbidden["error"]["code"].as_str(), Some("forbidden"));

    let (status, resolved) = resolve_effect(
        server,
        &world.admin_token,
        channel_id,
        &effect_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "resolution": "not_started",
        }),
    );
    assert_eq!(status, 200, "{resolved}");

    // Resolving a non-uncertain effect is invalid.
    let (status, invalid_state) = resolve_effect(
        server,
        &world.admin_token,
        channel_id,
        &effect_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "resolution": "completed",
        }),
    );
    assert_eq!(status, 409, "{invalid_state}");
    assert_eq!(
        invalid_state["error"]["code"].as_str(),
        Some("invalid_effect_state")
    );

    // An operator-style receipt has an account and no agent and is readable by
    // that account only.
    let operator_operation = uuid::Uuid::new_v4().to_string();
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .execute(
            "INSERT INTO mutation_receipts
             (channel_id, actor_account_id, operation_id, actor_agent_id, digest,
              kind, result_json, created_at)
             VALUES (?1, ?2, ?3, NULL, ?4, 'policy', ?5, '2026-01-01T00:00:00Z')",
            rusqlite::params![
                channel_id,
                world.member_account,
                operator_operation,
                "a".repeat(64),
                json!({"revision": 2}).to_string()
            ],
        )
        .expect("operator receipt");
    let (status, operator) = get(
        server.address,
        &format!("/v1/operations/{operator_operation}"),
        Some(&world.member_token),
    );
    assert_eq!(status, 200, "{operator}");
    assert_eq!(operator["kind"].as_str(), Some("policy"));
    assert_eq!(operator["result"]["revision"].as_i64(), Some(2));
    let (status, other) = get(
        server.address,
        &format!("/v1/operations/{operator_operation}"),
        Some(&world.admin_token),
    );
    assert_eq!(status, 404, "{other}");

    let _ = (&world.admin_agent, &carol_session, &world.member_token_b);
}
