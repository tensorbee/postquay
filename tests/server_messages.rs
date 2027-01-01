//! F-023 server message publication and receipt integration tests.
//!
//! Synthetic accounts, devices and one-use invites only. No real
//! identity provider, channel or message is contacted.

mod support;

use serde_json::{Value, json};
use support::server::{
    OrganisationSeed, TestServer, config_text, delete, get, invite, post, private_tempdir,
    wait_until_ready,
};

const ORG: &str = "33333333-3333-4333-8333-333333333333";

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

fn add_member(server: &TestServer, admin_token: &str, subject: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({"role": "member", "kind": "human", "name": subject}),
        Some(admin_token),
    );
    assert_eq!(status, 201, "add member failed: {body}");
    body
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

fn create_session(server: &TestServer, token: &str, channel_id: &str, agent_id: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
        Some(token),
    );
    assert_eq!(status, 201, "session creation failed: {body}");
    body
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
        "body": "Can you deploy?",
    })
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

#[test]
fn publish_replay_conflict_receipt_and_single_commit() {
    let server = start();
    let a = exchange(&server, "subject-a", "host-a");
    let a_token = access(&a);
    add_member(&server, &a_token, "subject-b");
    let b = exchange(&server, "subject-b", "host-b");
    let b_token = access(&b);
    let b_account = account(&b);

    let channel = create_channel(&server, &a_token);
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

    let session = create_session(&server, &a_token, channel_id, a_agent);
    let session_id = session["session_id"].as_str().expect("session id");

    let message_id = uuid::Uuid::new_v4().to_string();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let body = question(&message_id, &operation_id, 1, session_id, "builder");
    let (status, published) = publish(&server, &a_token, channel_id, &body);
    assert_eq!(status, 201, "{published}");
    assert_eq!(published["message_id"].as_str(), Some(message_id.as_str()));
    assert_eq!(published["replayed"].as_bool(), Some(false));
    let seq = published["seq"].as_i64().expect("seq");

    // A byte-identical replay returns the original IDs and writes nothing.
    let (status, replay) = publish(&server, &a_token, channel_id, &body);
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["message_id"].as_str(), Some(message_id.as_str()));
    assert_eq!(replay["seq"].as_i64(), Some(seq));
    assert_eq!(replay["replayed"].as_bool(), Some(true));
    assert_eq!(count(&server, "messages", channel_id), 1);
    assert_eq!(count(&server, "message_receipts", channel_id), 1);

    // Changed content on the same operation ID is a conflict and writes nothing.
    let mut changed = body.clone();
    changed["body"] = json!("Different content.");
    let (status, conflict) = publish(&server, &a_token, channel_id, &changed);
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"].as_str(),
        Some("operation_conflict")
    );
    assert_eq!(count(&server, "messages", channel_id), 1);

    // The sender reads its receipt; another account gets the uniform 404.
    let (status, receipt) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["message_id"].as_str(), Some(message_id.as_str()));
    assert_eq!(receipt["seq"].as_i64(), Some(seq));
    let (status, other) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&b_token),
    );
    assert_eq!(status, 404, "{other}");
    assert_eq!(other["error"]["code"].as_str(), Some("not_found"));
    let (status, unknown) = get(
        server.address,
        &format!("/v1/operations/{}", uuid::Uuid::new_v4()),
        Some(&a_token),
    );
    assert_eq!(status, 404, "{unknown}");

    // The addressed member can answer; the server derives the thread.
    let b_session = create_session(&server, &b_token, channel_id, b_agent);
    let answer = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": 1,
        "session_id": b_session["session_id"],
        "kind": "answer",
        "reply_to": message_id,
        "body": "Deployed.",
    });
    let (status, answered) = publish(&server, &b_token, channel_id, &answer);
    assert_eq!(status, 201, "{answered}");

    let connection = support::server::open_db(server.database());
    let (thread_id, parent_id, recipient): (String, Option<String>, Option<String>) = connection
        .query_row(
            "SELECT thread_id, parent_id, recipient_agent_id FROM messages
             WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![channel_id, answered["message_id"].as_str().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("answer row");
    assert_eq!(thread_id, message_id);
    assert_eq!(parent_id.as_deref(), Some(message_id.as_str()));
    assert_eq!(recipient.as_deref(), Some(a_agent));

    // One message event per committed message. Since F-024 the catch-up feed
    // joins the message record so a client can rebuild without a second call;
    // the event payload itself still carries only the message ID.
    let (status, events) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{events}");
    let published: Vec<&Value> = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|event| event["kind"].as_str() == Some("message_published"))
        .collect();
    assert_eq!(published.len(), 2);
    for event in &published {
        let message = event["message"].as_object().expect("joined message");
        assert!(message["seq"].as_i64().is_some());
        assert!(message["body"].as_str().is_some());
        assert_eq!(
            message["message_id"].as_str(),
            serde_json::from_str::<Value>(event["payload"].as_str().unwrap())
                .unwrap()["message_id"]
                .as_str()
        );
    }

    let _ = server.stop_gracefully();
}

#[test]
fn thread_kinds_and_requester_rules_are_enforced_over_http() {
    let server = start();
    let a = exchange(&server, "subject-a", "host-a");
    let a_token = access(&a);
    add_member(&server, &a_token, "subject-b");
    let b = exchange(&server, "subject-b", "host-b");
    let b_token = access(&b);
    let b_account = account(&b);

    let channel = create_channel(&server, &a_token);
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

    let a_session = create_session(&server, &a_token, channel_id, a_agent);
    let a_session_id = a_session["session_id"].as_str().expect("a session");
    let b_session = create_session(&server, &b_token, channel_id, b_agent);
    let b_session_id = b_session["session_id"].as_str().expect("b session");

    let root_id = uuid::Uuid::new_v4().to_string();
    let body = question(
        &root_id,
        &uuid::Uuid::new_v4().to_string(),
        1,
        a_session_id,
        "builder",
    );
    let (status, published) = publish(&server, &a_token, channel_id, &body);
    assert_eq!(status, 201, "{published}");

    // The requester cannot acknowledge or answer its own question.
    for kind in ["ack", "answer"] {
        let (status, refused) = publish(
            &server,
            &a_token,
            channel_id,
            &json!({
                "message_id": uuid::Uuid::new_v4().to_string(),
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": a_session_id,
                "kind": kind,
                "reply_to": root_id,
                "body": "",
            }),
        );
        assert_eq!(status, 403, "{kind}: {refused}");
        assert_eq!(refused["error"]["code"].as_str(), Some("not_requester"));
    }

    let ack_id = uuid::Uuid::new_v4().to_string();
    let (status, ack) = publish(
        &server,
        &b_token,
        channel_id,
        &json!({
            "message_id": ack_id,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": b_session_id,
            "kind": "ack",
            "reply_to": root_id,
            "body": "On it.",
        }),
    );
    assert_eq!(status, 201, "{ack}");

    // Never acknowledge an acknowledgement.
    let (status, refused) = publish(
        &server,
        &b_token,
        channel_id,
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": b_session_id,
            "kind": "ack",
            "reply_to": ack_id,
            "body": "",
        }),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_parent"));
    assert_eq!(refused["reason"], "not_answerable", "it is there");

    let answer_id = uuid::Uuid::new_v4().to_string();
    let (status, answer) = publish(
        &server,
        &b_token,
        channel_id,
        &json!({
            "message_id": answer_id,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": b_session_id,
            "kind": "answer",
            "reply_to": root_id,
            "body": "Deployed.",
        }),
    );
    assert_eq!(status, 201, "{answer}");

    // Only the requester resolves.
    let (status, refused) = publish(
        &server,
        &b_token,
        channel_id,
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": b_session_id,
            "kind": "resolution",
            "reply_to": answer_id,
            "body": "",
        }),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_requester"));

    let resolution_id = uuid::Uuid::new_v4().to_string();
    let (status, resolution) = publish(
        &server,
        &a_token,
        channel_id,
        &json!({
            "message_id": resolution_id,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": a_session_id,
            "kind": "resolution",
            "reply_to": answer_id,
            "body": "Approved.",
        }),
    );
    assert_eq!(status, 201, "{resolution}");

    // Resolved is terminal, and there is nothing left to do.
    let (status, refused) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages/{answer_id}/claim"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": a_session_id,
            "generation": 1,
        }),
        Some(&a_token),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("thread_resolved"));
    let (status, refused) = publish(
        &server,
        &b_token,
        channel_id,
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": b_session_id,
            "kind": "status",
            "reply_to": resolution_id,
            "subject": "open",
            "body": "",
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("thread_resolved"));

    // A resolution with no answer is refused.
    let silent_root = uuid::Uuid::new_v4().to_string();
    let (status, silent) = publish(
        &server,
        &a_token,
        channel_id,
        &json!({
            "message_id": silent_root,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": a_session_id,
            "kind": "question",
            "recipient": "builder",
            "subject": "silent",
            "body": "No answer.",
        }),
    );
    assert_eq!(status, 201, "{silent}");
    let (status, refused) = publish(
        &server,
        &a_token,
        channel_id,
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": a_session_id,
            "kind": "resolution",
            "reply_to": silent_root,
            "body": "",
        }),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("thread_not_answered")
    );

    // A bounded status is accepted and never asks for a response.
    let (status, status_message) = publish(
        &server,
        &b_token,
        channel_id,
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": b_session_id,
            "kind": "status",
            "reply_to": silent_root,
            "subject": "blocked",
            "body": "Waiting.",
        }),
    );
    assert_eq!(status, 201, "{status_message}");

    // Bad shapes, unknown kinds and fields F-030 owns.
    for (label, body) in [
        (
            "status marker too long",
            json!({
                "message_id": uuid::Uuid::new_v4().to_string(),
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": b_session_id,
                "kind": "status",
                "subject": "x".repeat(33),
                "body": "",
            }),
        ),
        (
            "question with parent",
            json!({
                "message_id": uuid::Uuid::new_v4().to_string(),
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": a_session_id,
                "kind": "question",
                "reply_to": root_id,
                "body": "",
            }),
        ),
        (
            "answer with subject",
            json!({
                "message_id": uuid::Uuid::new_v4().to_string(),
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": b_session_id,
                "kind": "answer",
                "reply_to": root_id,
                "subject": "subject",
                "body": "",
            }),
        ),
        (
            "resolution evidence",
            json!({
                "message_id": uuid::Uuid::new_v4().to_string(),
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": a_session_id,
                "kind": "resolution",
                "reply_to": root_id,
                "body": "",
                "evidence": "synthetic",
            }),
        ),
        (
            "lease field",
            json!({
                "message_id": uuid::Uuid::new_v4().to_string(),
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": a_session_id,
                "kind": "question",
                "lease_id": uuid::Uuid::new_v4().to_string(),
                "body": "",
            }),
        ),
        (
            "fence field",
            json!({
                "message_id": uuid::Uuid::new_v4().to_string(),
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": a_session_id,
                "kind": "question",
                "fence": 1,
                "body": "",
            }),
        ),
    ] {
        let (status, refused) = publish(&server, &a_token, channel_id, &body);
        assert_eq!(status, 400, "{label}: {refused}");
        assert_eq!(
            refused["error"]["code"].as_str(),
            Some("invalid_payload"),
            "{label}"
        );
    }
    let (status, refused) = publish(
        &server,
        &a_token,
        channel_id,
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": a_session_id,
            "kind": "bogus",
            "body": "",
        }),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_kind"));

    // Six committed messages in the first thread, one root plus one status in
    // the second, and every refusal wrote nothing.
    assert_eq!(count(&server, "messages", channel_id), 6);
    let _ = server.stop_gracefully();
}

#[test]
fn refusals_are_specific_and_write_nothing() {
    let server = start();
    let a = exchange(&server, "subject-a", "host-a");
    let token = access(&a);
    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    let session_id = session["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();

    // Unknown recipient.
    let body = question(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        1,
        &session_id,
        "nobody",
    );
    let (status, refused) = publish(&server, &token, &channel_id, &body);
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_recipient"));

    // Unknown parent for an answer.
    let answer = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": 1,
        "session_id": session_id,
        "kind": "answer",
        "reply_to": uuid::Uuid::new_v4().to_string(),
        "body": "no parent",
    });
    let (status, refused) = publish(&server, &token, &channel_id, &answer);
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("invalid_parent"));
    assert!(
        refused.get("reason").is_none(),
        "it may only be lost: {refused}"
    );

    // Caller identity fields are rejected before any lookup.
    for field in [
        "sender",
        "from",
        "username",
        "hostname",
        "device_id",
        "account_id",
        "agent_id",
        "agent_name",
        "thread_id",
        "org_id",
        "role",
    ] {
        let mut forged = question(
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
            1,
            &session_id,
            "infra",
        );
        forged[field] = json!("forged");
        let (status, refused) = publish(&server, &token, &channel_id, &forged);
        assert_eq!(status, 400, "{field}: {refused}");
        assert_eq!(refused["error"]["code"].as_str(), Some("invalid_payload"));
    }

    // Stale generation.
    {
        let connection = support::server::open_db(server.database());
        connection
            .execute(
                "UPDATE channels SET generation = 2 WHERE channel_id = ?1",
                rusqlite::params![channel_id],
            )
            .expect("generation");
    }
    let mut body = question(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        1,
        &session_id,
        "unused",
    );
    body.as_object_mut().unwrap().remove("recipient");
    let (status, refused) = publish(&server, &token, &channel_id, &body);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_generation"));

    // Archived channel.
    {
        let connection = support::server::open_db(server.database());
        connection
            .execute(
                "UPDATE channels SET state = 'archived' WHERE channel_id = ?1",
                rusqlite::params![channel_id],
            )
            .expect("archive");
    }
    let mut body = question(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        2,
        &session_id,
        "unused",
    );
    body.as_object_mut().unwrap().remove("recipient");
    let (status, refused) = publish(&server, &token, &channel_id, &body);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("channel_not_open"));

    // Closed session on an open channel.
    {
        let connection = support::server::open_db(server.database());
        connection
            .execute(
                "UPDATE channels SET state = 'open' WHERE channel_id = ?1",
                rusqlite::params![channel_id],
            )
            .expect("reopen");
    }
    let (status, ended) = delete(
        server.address,
        &format!("/v1/sessions/{session_id}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{ended}");
    let mut body = question(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        2,
        &session_id,
        "unused",
    );
    body.as_object_mut().unwrap().remove("recipient");
    let (status, refused) = publish(&server, &token, &channel_id, &body);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("session_closed"));

    // A fresh session bounds the plaintext body and subject.
    let fresh = create_session(&server, &token, &channel_id, &agent_id);
    let mut large = question(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        2,
        fresh["session_id"].as_str().expect("fresh session"),
        "unused",
    );
    large.as_object_mut().unwrap().remove("recipient");
    large["body"] = json!("b".repeat(65_537));
    let (status, refused) = publish(&server, &token, &channel_id, &large);
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("message_too_large"));

    assert_eq!(count(&server, "messages", &channel_id), 0);
    assert_eq!(count(&server, "message_receipts", &channel_id), 0);
    let _ = server.stop_gracefully();
}

#[test]
fn a_maximal_message_is_accepted_under_the_raised_body_cap() {
    let server = start();
    let a = exchange(&server, "subject-a", "host-a");
    let token = access(&a);
    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    let session = create_session(&server, &token, channel_id, agent_id);
    let session_id = session["session_id"].as_str().expect("session id");

    let mut body = question(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        1,
        session_id,
        "unused",
    );
    body.as_object_mut().unwrap().remove("recipient");
    body["subject"] = json!("s".repeat(512));
    body["body"] = json!("b".repeat(65_536));
    let (status, published) = publish(&server, &token, channel_id, &body);
    assert_eq!(status, 201, "{published}");

    let connection = support::server::open_db(server.database());
    let stored: (i64, i64) = connection
        .query_row(
            "SELECT length(subject), length(body) FROM messages WHERE message_id = ?1",
            rusqlite::params![published["message_id"].as_str().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("stored lengths");
    assert_eq!(stored, (512, 65_536));

    let _ = server.stop_gracefully();
}

#[test]
fn committed_messages_and_receipts_survive_a_restart() {
    let server = start();
    let a = exchange(&server, "subject-a", "host-a");
    let token = access(&a);
    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    let session = create_session(&server, &token, channel_id, agent_id);
    let session_id = session["session_id"].as_str().expect("session id");

    let message_id = uuid::Uuid::new_v4().to_string();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let mut body = question(&message_id, &operation_id, 1, session_id, "unused");
    body.as_object_mut().unwrap().remove("recipient");
    let (status, published) = publish(&server, &token, channel_id, &body);
    assert_eq!(status, 201, "{published}");
    let seq = published["seq"].as_i64().expect("seq");

    let server = server.restart();
    let (status, receipt) = get(
        server.address,
        &format!("/v1/operations/{operation_id}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["message_id"].as_str(), Some(message_id.as_str()));
    assert_eq!(receipt["seq"].as_i64(), Some(seq));

    let (status, replay) = publish(&server, &token, channel_id, &body);
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["message_id"].as_str(), Some(message_id.as_str()));
    assert_eq!(replay["replayed"].as_bool(), Some(true));
    assert_eq!(count(&server, "messages", channel_id), 1);

    let _ = server.stop_gracefully();
}

#[test]
fn an_events_page_marks_only_the_callers_notices_delivered() {
    let server = start();
    let a = exchange(&server, "subject-a", "host-a");
    let a_token = access(&a);
    add_member(&server, &a_token, "subject-b");
    let b = exchange(&server, "subject-b", "host-b");
    let b_token = access(&b);
    let b_account = account(&b);

    let channel = create_channel(&server, &a_token);
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let a_agent = channel["agent_id"].as_str().expect("agent id");
    create_session(&server, &a_token, channel_id, a_agent);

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
    let b_agent = redeemed["agent_id"].as_str().expect("agent").to_owned();
    let b_session = create_session(&server, &b_token, channel_id, &b_agent);
    let b_session_id = b_session["session_id"].as_str().expect("session id");

    let (status, requested) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/coordination/request"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "session_id": b_session_id,
            "revision": 0,
        }),
        Some(&b_token),
    );
    assert_eq!(status, 201, "{requested}");

    let (status, page) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&b_token),
    );
    assert_eq!(status, 200, "{page}");
    assert!(page["head_seq"].as_i64().is_some());

    let connection = support::server::open_db(server.database());
    let receipts = |recipient: &str| -> Vec<Option<String>> {
        let mut statement = connection
            .prepare(
                "SELECT delivered_at FROM notice_receipts
                 WHERE channel_id = ?1 AND recipient_agent_id = ?2
                 ORDER BY event_id",
            )
            .expect("prepare");
        statement
            .query_map(rusqlite::params![channel_id, recipient], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    let member_before = receipts(&b_agent);
    assert_eq!(member_before.len(), 1, "expected one receipt for member");
    assert!(
        member_before.iter().all(Option::is_some),
        "the caller's receipt is delivered"
    );
    let admin_before = receipts(a_agent);
    assert_eq!(admin_before.len(), 1, "expected one receipt for admin");
    assert!(
        admin_before.iter().all(Option::is_none),
        "another account's receipt is untouched"
    );

    // A page with no undelivered receipt submits no write and leaves every
    // timestamp unchanged (S6-R7).
    let (status, _) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&b_token),
    );
    assert_eq!(status, 200);
    assert_eq!(receipts(&b_agent), member_before);
    assert_eq!(receipts(a_agent), admin_before);

    let (status, _) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&a_token),
    );
    assert_eq!(status, 200);
    assert!(
        receipts(a_agent).iter().all(Option::is_some),
        "the admin's own page marks the admin's receipt"
    );

    let _ = server.stop_gracefully();
}

fn restart_with(server: TestServer, edit: impl FnOnce(&rusqlite::Connection)) -> TestServer {
    let (status, _stderr, directory) = server.stop_keep_directory();
    assert_eq!(status.and_then(|status| status.code()), Some(0));
    {
        let connection = support::server::open_db(directory.path().join("server.sqlite3"));
        edit(&connection);
    }
    let config = directory.path().join("server.toml");
    let restarted = TestServer::start(&config, directory);
    wait_until_ready(restarted.address);
    restarted
}

#[test]
fn a_retired_message_refuses_a_reply_but_replays_and_rejects_a_reused_id() {
    let server = start();
    let a = exchange(&server, "subject-a", "host-a");
    let a_token = access(&a);
    let channel = create_channel(&server, &a_token);
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let a_agent = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &a_token, &channel_id, &a_agent);
    let session_id = session["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();

    let message_id = uuid::Uuid::new_v4().to_string();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let body = json!({
        "message_id": message_id,
        "operation_id": operation_id,
        "generation": 1,
        "session_id": session_id,
        "kind": "status",
        "subject": "retired subject",
        "body": "retired body",
    });
    let (status, published) = publish(&server, &a_token, &channel_id, &body);
    assert_eq!(status, 201, "{published}");

    // A stopped-server fixture seeds a retirement exactly as a committed trim
    // would leave it: the message row is gone, the receipt and event remain,
    // and a `retiring` item scopes the delete through the recreated trigger.
    let orphan = uuid::Uuid::new_v4().to_string();
    let retired = message_id.clone();
    let channel = channel_id.clone();
    let retire_orphan = orphan.clone();
    let server = restart_with(server, move |connection| {
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("org");
        let job_id = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, 'policy', NULL, 1, 0,
                         '2030-01-01T00:00:00Z', 0,
                         'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                         'retiring', '{\"phase\":\"retiring\"}', '{}', '{}',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         NULL, NULL, NULL)",
                rusqlite::params![job_id, channel, org_id],
            )
            .expect("trim job");
        connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, 0, 'pending', NULL)",
                rusqlite::params![job_id, retired],
            )
            .expect("trim item");
        connection
            .execute(
                "DELETE FROM work_assignments WHERE channel_id = ?1 AND work_id = ?2",
                rusqlite::params![channel, retired],
            )
            .expect("work assignment");
        connection
            .execute(
                "DELETE FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![channel, retired],
            )
            .expect("retire message");
        for id in [retired.clone(), retire_orphan] {
            connection
                .execute(
                    "INSERT INTO message_retirements
                     (channel_id, org_id, message_id, thread_id, job_id,
                      retention_revision, retired_at)
                     VALUES (?1, ?2, ?3, ?3, ?4, 0, '2026-01-01T00:00:00Z')",
                    rusqlite::params![channel, org_id, id, job_id],
                )
                .expect("retirement");
        }
        connection
            .execute(
                "UPDATE trim_jobs SET phase = 'completed', outcome = 'completed',
                        completed_at = '2026-01-01T00:00:00Z',
                        updated_at = '2026-01-01T00:00:00Z'
                 WHERE job_id = ?1",
                rusqlite::params![job_id],
            )
            .expect("terminal job");
    });

    // A reply to a retired parent is `thread_retired` and writes nothing.
    for parent in [message_id.clone(), orphan.clone()] {
        let (status, reply) = publish(
            &server,
            &a_token,
            &channel_id,
            &json!({
                "message_id": uuid::Uuid::new_v4().to_string(),
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": session_id,
                "kind": "answer",
                "reply_to": parent,
                "body": "late reply",
            }),
        );
        assert_eq!(status, 409, "{reply}");
        assert_eq!(reply["error"]["code"].as_str(), Some("thread_retired"));
    }
    assert_eq!(count(&server, "messages", &channel_id), 0);

    // A byte-identical replay settles from the surviving receipt.
    let (status, replay) = publish(&server, &a_token, &channel_id, &body);
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["replayed"].as_bool(), Some(true));
    assert_eq!(replay["message_id"].as_str(), Some(message_id.as_str()));

    // A new operation reusing the retired message ID is a conflict.
    let mut reused = body.clone();
    reused["operation_id"] = json!(uuid::Uuid::new_v4().to_string());
    let (status, conflict) = publish(&server, &a_token, &channel_id, &reused);
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"].as_str(),
        Some("operation_conflict")
    );
    assert_eq!(count(&server, "messages", &channel_id), 0);

    let _ = server.stop_gracefully();
}

/// The real-server acceptance demonstration for ruling S4-R1: a real `postquay
/// serve` behind a TCP proxy that drops the first publish response (or the
/// request), driven through the production daemon, client and worker path. It
/// runs only inside a disposable Secret Service, like the F-022 profile flow,
/// and never touches the developer keyring.
#[cfg(target_os = "linux")]
mod proxy_acceptance {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};
    use support::proxy::DroppingProxy;

    const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE";
    const TEST_NAME: &str =
        "proxy_acceptance::dropped_first_response_is_settled_by_the_receipt_or_replay";

    fn tools_available() -> bool {
        let dbus = Command::new("dbus-run-session")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        let keyring = Command::new("gnome-keyring-daemon")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        dbus && keyring
    }

    fn private_dir(path: &Path) {
        std::fs::create_dir_all(path).expect("create directory");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }

    struct ServiceGuard {
        child: Child,
    }

    impl Drop for ServiceGuard {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    fn command(home: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
        command.env("POSTQUAY_HOME", home).env("BROWSER", "true");
        command
    }

    fn run(home: &Path, args: &[&str]) -> Output {
        command(home).args(args).output().expect("run postquay")
    }

    fn run_stdin(home: &Path, args: &[&str], input: &str) -> Output {
        let mut child = command(home)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn postquay");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .or_else(|error| match error.kind() {
                // The command refused its arguments without reading its input.
                std::io::ErrorKind::BrokenPipe => Ok(()),
                _ => Err(error),
            })
            .expect("write stdin");
        child.wait_with_output().expect("wait for postquay")
    }

    fn session_args<'a>(binding: &'a str, args: &'a [&'a str]) -> Vec<&'a str> {
        let mut all = vec![
            "session",
            "launch",
            "--binding",
            binding,
            "--",
            env!("CARGO_BIN_EXE_postquay"),
        ];
        all.extend_from_slice(args);
        all
    }

    fn session_run_stdin(
        home: &Path,
        cwd: &Path,
        binding: &str,
        args: &[&str],
        input: &str,
    ) -> Output {
        let mut child = command(home)
            .current_dir(cwd)
            .args(session_args(binding, args))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn session");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .or_else(|error| match error.kind() {
                // The command refused its arguments without reading its input.
                std::io::ErrorKind::BrokenPipe => Ok(()),
                _ => Err(error),
            })
            .expect("write stdin");
        child.wait_with_output().expect("wait for session")
    }

    fn envelope(output: &Output) -> Value {
        let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
        serde_json::from_str(stdout.trim())
            .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
    }

    fn ok(home: &Path, args: &[&str]) -> Value {
        let output = run(home, args);
        let value = envelope(&output);
        assert!(
            output.status.success(),
            "{args:?} failed: {value} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        value
    }

    fn start_daemon(home: &Path) -> ServiceGuard {
        let child = command(home)
            .args(["service", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service");
        let guard = ServiceGuard { child };
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let output = run(home, &["service", "status"]);
            let value = envelope(&output);
            if value["data"]["state"].as_str() == Some("running") {
                return guard;
            }
            if Instant::now() >= deadline {
                panic!("service did not become ready: {value}");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn admin_token(server: &TestServer) -> String {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, "synthetic-subject", None),
                "device": {"hostname_label": "synthetic-proxy-admin", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "admin exchange failed: {body}");
        body["access_token"]
            .as_str()
            .expect("admin access token")
            .to_owned()
    }

    fn count_for_message(server: &TestServer, channel_id: &str, message_id: &str) -> (i64, i64) {
        let connection = support::server::open_db(server.database());
        let messages: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![channel_id, message_id],
                |row| row.get(0),
            )
            .expect("messages");
        let events: i64 = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1 AND kind = 'message_published'
                   AND json_extract(payload, '$.message_id') = ?2",
                rusqlite::params![channel_id, message_id],
                |row| row.get(0),
            )
            .expect("events");
        (messages, events)
    }

    fn count_receipts(server: &TestServer, channel_id: &str, operation_id: &str) -> i64 {
        let connection = support::server::open_db(server.database());
        connection
            .query_row(
                "SELECT count(*) FROM message_receipts
                 WHERE channel_id = ?1 AND operation_id = ?2",
                rusqlite::params![channel_id, operation_id],
                |row| row.get(0),
            )
            .expect("receipts")
    }

    #[test]
    fn dropped_first_response_is_settled_by_the_receipt_or_replay() {
        if std::env::var_os(ENV_MARKER).is_none() {
            if !tools_available() {
                crate::support::skip::no_secret_service();
                return;
            }
            let temp = tempfile::tempdir().expect("temp dir");
            let runtime = temp.path().join("run");
            let data = temp.path().join("data");
            let config = temp.path().join("config");
            let cache = temp.path().join("cache");
            for path in [&runtime, &data, &config, &cache] {
                private_dir(path);
            }
            let status = Command::new("dbus-run-session")
                .arg("--")
                .arg(std::env::current_exe().expect("current test binary"))
                .arg(TEST_NAME)
                .arg("--exact")
                .arg("--nocapture")
                .env(ENV_MARKER, "1")
                .env("HOME", temp.path())
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("XDG_DATA_HOME", &data)
                .env("XDG_CONFIG_HOME", &config)
                .env("XDG_CACHE_HOME", &cache)
                .env_remove("POSTQUAY_HOME")
                .status()
                .expect("run dbus-run-session");
            assert!(
                status.success(),
                "the disposable Secret Service proxy flow failed"
            );
            return;
        }
        run_proxy_flow();
    }

    fn run_proxy_flow() {
        // Start a disposable Secret Service in this dbus session.
        let mut keyring = Command::new("gnome-keyring-daemon")
            .args(["--unlock", "--components=secrets"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start gnome-keyring-daemon");
        keyring
            .stdin
            .take()
            .expect("keyring stdin")
            .write_all(b"synthetic-unlock\n")
            .expect("write keyring password");
        let status = keyring.wait().expect("wait for gnome-keyring-daemon");
        assert!(status.success(), "gnome-keyring-daemon failed to start");
        std::thread::sleep(Duration::from_millis(500));

        let server_dir = private_tempdir();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy listener");
        let proxy_port = proxy_listener.local_addr().expect("proxy addr").port();
        let proxy_origin = format!("http://127.0.0.1:{proxy_port}");
        let config_path = server_dir.path().join("server.toml");
        std::fs::write(
            &config_path,
            format!(
                "public_origin = \"{proxy_origin}\"\n\
                 [server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n\
                 [auth]\n\
                 access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
                 [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
                 admin = \"synthetic-subject\"\n",
                server_dir.path().display(),
            ),
        )
        .expect("write server config");
        let server = TestServer::start(&config_path, server_dir);
        wait_until_ready(server.address);
        let proxy = DroppingProxy::from_listener(proxy_listener, server.address);
        assert_eq!(
            proxy.address().to_string(),
            format!("127.0.0.1:{proxy_port}")
        );

        let home = private_tempdir();
        let _daemon = start_daemon(home.path());

        // Sign in through the proxy so every later call takes the proxy path.
        let login = run(
            home.path(),
            &[
                "connect",
                &format!(
                    "{proxy_origin}/join/{}",
                    invite(server.address, "synthetic-subject", None)
                ),
                "--profile",
                "eng",
                "--yes",
                "--json",
            ],
        );
        let login_value = envelope(&login);
        assert!(
            login.status.success(),
            "login through the proxy failed: {login_value} stderr={}",
            String::from_utf8_lossy(&login.stderr)
        );
        let ops_login = run(
            home.path(),
            &[
                "connect",
                &format!(
                    "{proxy_origin}/join/{}",
                    invite(server.address, "synthetic-subject", None)
                ),
                "--profile",
                "ops",
                "--yes",
                "--json",
            ],
        );
        let ops_value = envelope(&ops_login);
        assert!(
            ops_login.status.success(),
            "the second login through the proxy failed: {ops_value} stderr={}",
            String::from_utf8_lossy(&ops_login.stderr)
        );
        let ops_account_id = ops_value["data"]["account"]["account_id"]
            .as_str()
            .expect("ops account")
            .to_owned();

        let channel = ok(
            home.path(),
            &[
                "channel",
                "create",
                "remote",
                "--profile",
                "eng",
                "--agent",
                "infra",
            ],
        );
        let remote_channel_id = channel["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        ok(
            home.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );

        // A second agent in the same channel is the addressed recipient. The
        // invitation is bound to the ops account and redeemed through the proxy.
        let token = admin_token(&server);
        let (status, invitation) = post(
            server.address,
            &format!("/v1/channels/{remote_channel_id}/invitations"),
            &json!({"intended_account_id": ops_account_id, "agent_name": "builder"}),
            Some(&token),
        );
        assert_eq!(status, 201, "invitation creation failed: {invitation}");
        let invite = invitation["invite"].as_str().expect("invite").to_owned();
        let join = run_stdin(
            home.path(),
            &["channel", "join", "--profile", "ops", "--stdin", "--yes"],
            &format!("{invite}\n"),
        );
        let joined = envelope(&join);
        assert!(
            join.status.success(),
            "join failed: {joined} stderr={}",
            String::from_utf8_lossy(&join.stderr)
        );

        let workspace = tempfile::tempdir().expect("workspace");
        let bound = ok(
            home.path(),
            &[
                "bind",
                workspace.path().to_str().expect("path"),
                "--channel",
                "remote",
                "--profile",
                "eng",
                "--agent",
                "infra",
            ],
        );
        let binding = bound["data"]["binding"]
            .as_str()
            .expect("binding")
            .to_owned();

        // Variant A: the POST commits, the response is lost, and the receipt
        // lookup returns the original IDs without a re-post.
        let operation_a = uuid::Uuid::new_v4().to_string();
        let question_a = json!({
            "operation_id": operation_a,
            "to": "builder",
            "kind": "question",
            "subject": "Proxy window A",
            "body": "Can the first response be lost?",
            "requires_response": true,
        });
        proxy.drop_next_response();
        let sent_a = session_run_stdin(
            home.path(),
            workspace.path(),
            &binding,
            &["agent", "send", "--stdin", "--json"],
            &question_a.to_string(),
        );
        let sent_a_value = envelope(&sent_a);
        assert!(
            sent_a.status.success(),
            "variant A send failed: {sent_a_value} stderr={}",
            String::from_utf8_lossy(&sent_a.stderr)
        );
        assert_eq!(sent_a_value["data"]["state"].as_str(), Some("accepted"));
        assert_eq!(
            sent_a_value["data"]["replayed"].as_bool(),
            Some(true),
            "the receipt lookup settles the lost response"
        );
        let message_a = sent_a_value["data"]["message_id"]
            .as_str()
            .expect("message id")
            .to_owned();
        let seq_a = sent_a_value["data"]["remote_seq"]
            .as_i64()
            .expect("remote sequence");
        assert!(seq_a >= 1, "{sent_a_value}");

        let (status, receipt_a) = get(
            server.address,
            &format!("/v1/operations/{operation_a}"),
            Some(&token),
        );
        assert_eq!(status, 200, "{receipt_a}");
        assert_eq!(
            receipt_a["message_id"].as_str(),
            Some(message_a.as_str()),
            "the receipt carries the original message id"
        );
        assert_eq!(receipt_a["seq"].as_i64(), Some(seq_a));
        assert_eq!(
            count_for_message(&server, &remote_channel_id, &message_a),
            (1, 1),
            "one message row and one message_published event"
        );
        assert_eq!(count_receipts(&server, &remote_channel_id, &operation_a), 1);

        // Variant B: the POST never reaches the server, the lookup 404s, and
        // the identical re-post commits. A later identical send replays it.
        let operation_b = uuid::Uuid::new_v4().to_string();
        let question_b = json!({
            "operation_id": operation_b,
            "to": "builder",
            "kind": "question",
            "subject": "Proxy window B",
            "body": "Can the first request be dropped?",
            "requires_response": true,
        });
        proxy.drop_next_request();
        let sent_b = session_run_stdin(
            home.path(),
            workspace.path(),
            &binding,
            &["agent", "send", "--stdin", "--json"],
            &question_b.to_string(),
        );
        let sent_b_value = envelope(&sent_b);
        assert!(
            sent_b.status.success(),
            "variant B send failed: {sent_b_value} stderr={}",
            String::from_utf8_lossy(&sent_b.stderr)
        );
        assert_eq!(sent_b_value["data"]["state"].as_str(), Some("accepted"));
        assert_eq!(
            sent_b_value["data"]["replayed"].as_bool(),
            Some(false),
            "the second attempt is the commit"
        );
        let message_b = sent_b_value["data"]["message_id"]
            .as_str()
            .expect("message id")
            .to_owned();
        let seq_b = sent_b_value["data"]["remote_seq"]
            .as_i64()
            .expect("remote sequence");
        assert!(seq_b >= 1, "{sent_b_value}");
        assert_eq!(
            count_for_message(&server, &remote_channel_id, &message_b),
            (1, 1),
            "the re-post commits exactly once"
        );
        assert_eq!(count_receipts(&server, &remote_channel_id, &operation_b), 1);

        // A later identical send returns the stored message and the server
        // answers with the original IDs and `replayed: true`.
        let replay = session_run_stdin(
            home.path(),
            workspace.path(),
            &binding,
            &["agent", "send", "--stdin", "--json"],
            &question_b.to_string(),
        );
        let replay_value = envelope(&replay);
        assert!(
            replay.status.success(),
            "variant B replay failed: {replay_value} stderr={}",
            String::from_utf8_lossy(&replay.stderr)
        );
        assert_eq!(replay_value["data"]["state"].as_str(), Some("accepted"));
        assert_eq!(
            replay_value["data"]["replayed"].as_bool(),
            Some(true),
            "the later re-post is a replay"
        );
        assert_eq!(
            replay_value["data"]["message_id"].as_str(),
            Some(message_b.as_str())
        );
        assert_eq!(replay_value["data"]["remote_seq"].as_i64(), Some(seq_b));
        assert_eq!(
            count_for_message(&server, &remote_channel_id, &message_b),
            (1, 1),
            "a replay writes no second row"
        );
        assert_eq!(count_receipts(&server, &remote_channel_id, &operation_b), 1);

        let _ = server.stop_gracefully();
    }
}

#[test]
fn shared_tasks_respect_distinct_sessions_and_from_join_history() {
    let server = start();
    let owner = access(&exchange(&server, "subject-a", "author-device"));
    add_member(&server, &owner, "subject-b");
    add_member(&server, &owner, "subject-c");
    let peer = access(&exchange(&server, "subject-b", "peer-device"));
    let newcomer = access(&exchange(&server, "subject-c", "later-device"));
    let capabilities = get(server.address, "/v1/session", Some(&owner)).1;
    assert_eq!(capabilities["capabilities"][0], "task_memory_v1");
    let (status, channel) = post(
        server.address,
        "/v1/channels",
        &json!({"name": "task-memory", "agent": "builder", "visibility": "team_open",
                "history_policy": "from_join"}),
        Some(&owner),
    );
    assert_eq!(status, 201, "{channel}");
    let channel_id = channel["channel_id"].as_str().expect("channel");
    let owner_session = create_session(
        &server,
        &owner,
        channel_id,
        channel["agent_id"].as_str().expect("agent"),
    );
    let join = |name: &str, token: &str| {
        let (status, reply) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/join"),
            &json!({"agent_name": name}),
            Some(token),
        );
        assert_eq!(status, 201, "{reply}");
        create_session(
            &server,
            token,
            channel_id,
            reply["agent_id"].as_str().expect("joined agent"),
        )
    };
    let peer_session = join("peer", &peer);
    let endpoint = format!("/v1/channels/{channel_id}/task-memory");
    let operation = uuid::Uuid::new_v4();
    let task = uuid::Uuid::new_v4();
    let payload = json!({
        "operation_id": operation.to_string(), "session_id": owner_session["session_id"], "generation": 1, "task_id": task.to_string(),
        "records": [
            {"source_event_id": uuid::Uuid::new_v4().to_string(), "kind": "brief", "title": "Synthetic shared task", "text": "Follow the decision"},
            {"source_event_id": uuid::Uuid::new_v4().to_string(), "kind": "decision", "text": "Share this synthetic decision"}
        ],
    });
    let (status, receipt) = post(server.address, &endpoint, &payload, Some(&owner));
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["task_id"], task.to_string());
    assert_eq!(
        post(server.address, &endpoint, &payload, Some(&owner)),
        (200, receipt.clone())
    );
    assert_eq!(count(&server, "shared_task_events", channel_id), 2);
    assert_eq!(count(&server, "shared_task_receipts", channel_id), 1);
    let mut different = payload.clone();
    different["records"][0]["text"] = json!("Different shared body");
    assert_eq!(
        post(server.address, &endpoint, &different, Some(&owner)).0,
        409
    );
    let mut claimed = payload.clone();
    claimed["records"][0]["author_agent_id"] = json!("synthetic-forgery");
    assert_eq!(
        post(server.address, &endpoint, &claimed, Some(&owner)).0,
        400
    );
    let feed = |token: &str, session: &Value, id: Option<uuid::Uuid>| {
        let session_id = session["session_id"].as_str().expect("remote session");
        let path = format!(
            "{endpoint}?session_id={session_id}{}",
            id.map_or_else(String::new, |task| format!("&task_id={task}"))
        );
        get(server.address, &path, Some(token))
    };
    let (status, page) = feed(&peer, &peer_session, Some(task));
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["events"][0]["author"]["agent_id"], channel["agent_id"]);
    assert_eq!(
        page["events"][1]["record"]["text"],
        "Share this synthetic decision"
    );
    assert_eq!(feed(&peer, &owner_session, Some(task)).0, 404);
    assert_eq!(feed(&newcomer, &owner_session, Some(task)).0, 404);
    let newer_session = join("new", &newcomer);
    assert_eq!(feed(&newcomer, &newer_session, Some(task)).0, 404);
    let (status, new_feed) = feed(&newcomer, &newer_session, None);
    assert_eq!(status, 200, "{new_feed}");
    assert_eq!(new_feed["events"], json!([]));

    // The ordinary event feed still receives normal messages, and never sees
    // task payloads even when they were published between two channel events.
    let (status, sent) = publish(
        &server,
        &owner,
        channel_id,
        &question(
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
            1,
            owner_session["session_id"].as_str().expect("session"),
            "peer",
        ),
    );
    assert_eq!(status, 201, "{sent}");
    let (status, ordinary) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0"),
        Some(&peer),
    );
    assert_eq!(status, 200, "{ordinary}");
    let ordinary = ordinary.to_string();
    assert!(ordinary.contains("deploy"));
    assert!(!ordinary.contains("Synthetic shared task"));
}

#[test]
fn shared_updates_keep_conflicting_briefs_and_reject_a_replaced_anchor() {
    let server = start();
    let owner = access(&exchange(&server, "subject-a", "author-device"));
    add_member(&server, &owner, "subject-b");
    let peer = access(&exchange(&server, "subject-b", "peer-device"));
    let (status, channel) = post(
        server.address,
        "/v1/channels",
        &json!({"name": "task-edits", "agent": "builder", "visibility": "team_open", "history_policy": "from_join"}),
        Some(&owner),
    );
    assert_eq!(status, 201, "{channel}");
    let channel_id = channel["channel_id"].as_str().expect("channel");
    let owner_session = create_session(
        &server,
        &owner,
        channel_id,
        channel["agent_id"].as_str().expect("agent"),
    );
    let (status, joined) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/join"),
        &json!({"agent_name": "peer"}),
        Some(&peer),
    );
    assert_eq!(status, 201, "{joined}");
    let peer_session = create_session(
        &server,
        &peer,
        channel_id,
        joined["agent_id"].as_str().expect("peer agent"),
    );
    let endpoint = format!("/v1/channels/{channel_id}/task-memory");
    let task = uuid::Uuid::new_v4().to_string();
    let original = uuid::Uuid::new_v4().to_string();
    let mut publication = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(), "session_id": owner_session["session_id"],
        "generation": 1, "task_id": task, "restore_epoch": uuid::Uuid::new_v4().to_string(),
        "records": [{"source_event_id": original, "kind": "brief", "title": "Initial brief", "text": "Synthetic goal"}],
    });
    let (status, rejected) = post(server.address, &endpoint, &publication, Some(&owner));
    assert_eq!(status, 409, "{rejected}");
    assert_eq!(rejected["error"]["code"], "server_regression");
    assert_eq!(count(&server, "shared_task_events", channel_id), 0);
    publication["restore_epoch"] = json!(uuid::Uuid::nil().to_string());
    let (status, share) = post(server.address, &endpoint, &publication, Some(&owner));
    assert_eq!(status, 200, "{share}");
    let anchor = json!({"order": share["last_order"], "event_id": original});
    let append = format!("{endpoint}/{task}/updates");
    let make = |session: &Value,
                kind: &str,
                title: Option<&str>,
                text: &str,
                expected: Option<i64>| {
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(), "session_id": session["session_id"],
            "generation": 1, "expected_brief_revision": expected, "anchor": anchor,
            "record": {"source_event_id": uuid::Uuid::new_v4().to_string(), "kind": kind, "title": title, "text": text},
        })
    };
    let primary = make(&owner_session, "progress", None, "Owner progress", None);
    let secondary = make(&peer_session, "progress", None, "Peer progress", None);
    let progress = std::thread::scope(|threads| {
        let first = threads.spawn(|| post(server.address, &append, &primary, Some(&owner)));
        let second = threads.spawn(|| post(server.address, &append, &secondary, Some(&peer)));
        [
            first.join().expect("first append"),
            second.join().expect("second append"),
        ]
    });
    for (status, receipt) in &progress {
        assert_eq!(*status, 200, "{receipt}");
        assert_eq!(receipt["outcome"], "committed");
    }
    assert_ne!(progress[0].1["order"], progress[1].1["order"]);
    let first = make(
        &owner_session,
        "brief",
        Some("Accepted brief"),
        "One edit",
        Some(1),
    );
    let stale = make(
        &peer_session,
        "brief",
        Some("Competing brief"),
        "Other edit",
        Some(1),
    );
    let (status, accepted) = post(server.address, &append, &first, Some(&owner));
    assert_eq!(status, 200, "{accepted}");
    assert_eq!(accepted["brief_revision"], 2);
    let (status, conflict) = post(server.address, &append, &stale, Some(&peer));
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(conflict["outcome"], "stale_revision");
    assert_eq!(conflict["error"]["code"], "stale_revision");
    assert_eq!(conflict["brief_revision"], 2);
    assert_eq!(
        post(server.address, &append, &stale, Some(&peer)),
        (409, conflict)
    );
    let mut replaced_anchor = make(&peer_session, "progress", None, "Quarantined replay", None);
    replaced_anchor["anchor"]["event_id"] = json!(uuid::Uuid::new_v4().to_string());
    let (status, error) = post(server.address, &append, &replaced_anchor, Some(&peer));
    assert_eq!(status, 409, "{error}");
    assert_eq!(error["error"]["code"], "server_regression");
    let session = peer_session["session_id"].as_str().expect("peer session");
    let path = format!("{endpoint}?session_id={session}&task_id={task}");
    let (status, old) = get(server.address, &path, Some(&peer));
    assert_eq!(status, 200, "{old}");
    assert!(!old.to_string().contains("Competing brief"));
    let (status, current) = get(
        server.address,
        &format!("{path}&include_conflicts=true"),
        Some(&peer),
    );
    assert_eq!(status, 200, "{current}");
    let events = current["events"].as_array().expect("feed");
    assert_eq!(events.len(), 5);
    assert_eq!(events[4]["record"]["title"], "Competing brief");
    assert_eq!(events[4]["brief_applied"], false);
    assert_eq!(current["brief"]["title"], "Accepted brief");
    assert_eq!(current["brief"]["revision"], 2);
    let position = anchor["order"].as_i64().expect("recorded order");
    let anchored = format!("{path}&include_conflicts=true&anchor_order={position}");
    let (status, valid_read) = get(
        server.address,
        &format!("{anchored}&anchor_event_id={original}"),
        Some(&peer),
    );
    assert_eq!(status, 200, "{valid_read}");
    let replaced = uuid::Uuid::new_v4();
    let (status, stale_read) = get(
        server.address,
        &format!("{anchored}&anchor_event_id={replaced}"),
        Some(&peer),
    );
    assert_eq!(status, 409, "{stale_read}");
    assert_eq!(stale_read["error"]["code"], "server_regression");
    let reconciled = make(
        &peer_session,
        "brief",
        Some("Reconciled brief"),
        "An explicit follow-up edit",
        Some(2),
    );
    let (status, receipt) = post(server.address, &append, &reconciled, Some(&peer));
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["brief_revision"], 3);
    let (status, current) = get(
        server.address,
        &format!("{path}&include_conflicts=true"),
        Some(&peer),
    );
    assert_eq!(status, 200, "{current}");
    assert_eq!(current["brief"]["title"], "Reconciled brief");
    assert_eq!(current["events"][4]["record"]["title"], "Competing brief");

    let queued = make(
        &peer_session,
        "progress",
        None,
        "Never silently replay",
        None,
    );
    {
        let db = server.open_db();
        db.execute(
            "UPDATE channel_lifecycle SET phase = 'archived' WHERE channel_id = ?1",
            [channel_id],
        )
        .expect("fixture enters archive");
    }
    let (_, refusal) = post(server.address, &append, &queued, Some(&peer));
    assert_eq!(refusal["error"]["code"], "channel_not_open");
    {
        let db = server.open_db();
        db.execute(
            "UPDATE channel_lifecycle SET phase = 'open' WHERE channel_id = ?1",
            [channel_id],
        )
        .expect("fixture reopens channel");
        db.execute(
            "UPDATE channels SET generation = generation + 1 WHERE channel_id = ?1",
            [channel_id],
        )
        .expect("fixture advances generation");
    }
    let (_, refusal) = post(server.address, &append, &queued, Some(&peer));
    assert_eq!(refusal["error"]["code"], "stale_generation");
    let peer_agent = joined["agent_id"].as_str().expect("peer agent");
    let db = server.open_db();
    db.execute(
        "UPDATE channel_memberships SET state = 'revoked' WHERE channel_id = ?1 AND agent_id = ?2",
        [channel_id, peer_agent],
    )
    .expect("fixture revokes the peer");
    let mut queued = queued;
    queued["generation"] = json!(2);
    let (status, _) = post(server.address, &append, &queued, Some(&peer));
    assert_eq!(status, 404);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM shared_task_events WHERE task_id = ?1",
            [&task],
            |row| row.get::<_, i64>(0),
        )
        .expect("only authorised events"),
        6
    );
}

#[test]
fn pre_send_policy_guards_publication_and_keeps_fixture_text_out_of_storage() {
    let server = start();
    let token = access(&exchange(&server, "subject-a", "fixture-host"));
    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"].as_str().unwrap();
    let session = create_session(
        &server,
        &token,
        channel_id,
        channel["agent_id"].as_str().unwrap(),
    );
    let session_id = session["session_id"].as_str().unwrap();
    let (status, policy) = post(
        server.address,
        "/v1/content-policy",
        &json!({"action": "set", "project": null, "policy": {
            "rules": [{"id": "org-wording", "pattern": "retired[ ]wording", "field": "subject"}]
        }}),
        Some(&token),
    );
    assert_eq!(status, 200, "{policy}");
    let fixtures = [
        ("aws-access-key", format!("AKIA{}", "Q".repeat(16))),
        ("aws-account-id", "123456789012".into()),
        (
            "aws-arn",
            "arn:aws:iam::123456789012:role/Disposable".into(),
        ),
        ("private-key", "-----BEGIN OPENSSH PRIVATE KEY-----".into()),
        ("internal-ip", "10.72.64.28".into()),
        ("clinical-identifier", "MRN: FIXTURE9898".into()),
        ("org-wording", "retired wording".into()),
    ];
    let mut input = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": 1,
        "session_id": session_id,
        "kind": "status",
        "subject": "Synthetic check",
        "body": "Synthetic body",
    });
    for (rule, fixture) in &fixtures {
        let field = if *rule == "org-wording" {
            "subject"
        } else {
            "body"
        };
        let reliable = input[field].clone();
        input[field] = json!(format!("First line\n{fixture}"));
        let (status, reply) = publish(&server, &token, channel_id, &input);
        assert_eq!(status, 422, "{reply}");
        assert_eq!(reply["error"]["code"], "content_policy_rejected");
        assert_eq!(
            reply["error"]["details"],
            json!({
                "rule_id": rule, "location": {"field": field, "line": 2}
            })
        );
        assert!(!reply.to_string().contains(fixture));
        input[field] = reliable;
    }
    assert_eq!(count(&server, "messages", channel_id), 0);
    assert_eq!(count(&server, "message_receipts", channel_id), 0);
    let (status, reply) = publish(&server, &token, channel_id, &input);
    assert_eq!(status, 201, "{reply}");
    let db = server.database();
    let wal = db.with_file_name("server.sqlite3-wal");
    let wal_bytes = std::fs::read(wal).unwrap_or_default();
    let (_, logs, _directory) = server.stop_keep_directory();
    let db_bytes = std::fs::read(db).unwrap();
    for (_, fixture) in &fixtures {
        assert!(!logs.contains(fixture));
        for bytes in [&db_bytes, &wal_bytes] {
            assert!(
                !bytes
                    .windows(fixture.len())
                    .any(|window| window == fixture.as_bytes())
            );
        }
    }
}

#[test]
fn channel_decisions_enforce_membership_and_visible_sources() {
    let server = start();
    let lead = access(&exchange(&server, "subject-a", "host-a"));
    add_member(&server, &lead, "subject-b");
    let other = access(&exchange(&server, "subject-b", "host-b"));
    let channel = create_channel(&server, &lead);
    let channel_id = channel["channel_id"].as_str().unwrap();
    let session = create_session(
        &server,
        &lead,
        channel_id,
        channel["agent_id"].as_str().unwrap(),
    );
    let session_id = session["session_id"].as_str().unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let (status, result) = publish(
        &server,
        &lead,
        channel_id,
        &json!({
            "message_id": thread, "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1, "session_id": session_id, "kind": "status",
            "subject": "Synthetic stand-up", "body": "Review the fixture",
        }),
    );
    assert_eq!(status, 201, "{result}");
    let send = |token: &str, input: Value| {
        post(
            server.address,
            &format!("/v1/channels/{channel_id}/decisions"),
            &json!({"scope": "channel", "session_id": session_id, "input": input}),
            Some(token),
        )
    };
    let (status, created) = send(
        &lead,
        json!({
            "action": "pin", "operation_id": uuid::Uuid::new_v4().to_string(),
            "decision": "Inspect the synthetic fixture.", "source_thread": thread,
        }),
    );
    assert_eq!(status, 200, "{created}");
    let (status, _) = send(&other, json!({"action": "list"}));
    assert_eq!(status, 404);
    let (status, visible) = send(&lead, json!({"action": "list", "active": true}));
    assert_eq!(status, 200, "{visible}");
    assert_eq!(visible["decisions"][0]["source"]["thread_id"], thread);
    let first = created["decision_id"].as_str().unwrap();
    let advanced = std::thread::scope(|tasks| {
        let replace = || {
            send(
                &lead,
                json!({
                    "action": "supersede", "operation_id": uuid::Uuid::new_v4().to_string(),
                    "decision": "Use the replacement fixture.", "predecessor": first,
                }),
            )
        };
        let a = tasks.spawn(replace);
        let b = tasks.spawn(replace);
        let mut codes = [a.join().unwrap().0, b.join().unwrap().0];
        codes.sort();
        codes
    });
    assert_eq!(advanced, [200, 409]);
    let (_, active) = send(&lead, json!({"action": "list", "active": true}));
    assert_eq!(active["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(active["decisions"][0]["predecessor"], first);

    let (status, _) = send(
        &lead,
        json!({
            "action": "pin", "operation_id": uuid::Uuid::new_v4().to_string(),
            "decision": "Invisible source.", "source_thread": uuid::Uuid::new_v4().to_string(),
        }),
    );
    assert_eq!(status, 404);
}
