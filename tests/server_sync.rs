//! F-024 server events page and fixed-head snapshot integration tests.
//!
//! Synthetic accounts, devices and an in-process OIDC issuer only.

mod support;

use serde_json::{Value, json};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, post, private_tempdir, wait_until_ready,
};

const ORG_A: &str = "33333333-3333-4333-8333-333333333333";
const ORG_B: &str = "44444444-4444-4444-8444-444444444444";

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

fn exchange(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    organisation: &str,
) -> Value {
    let token = issuer.browser_token(subject, nonce);
    let body = json!({
        "id_token": token,
        "flow": "browser",
        "nonce": nonce,
        "organisation_id": organisation,
        "device": {"hostname_label": "host-synthetic", "platform": "linux"},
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

fn publish_question(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    generation: i64,
    body_text: &str,
) -> Value {
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": generation,
            "session_id": session_id,
            "kind": "question",
            "subject": "deploy",
            "body": body_text,
        }),
        Some(token),
    );
    assert_eq!(status, 201, "publish failed: {body}");
    body
}

#[test]
fn events_page_is_exclusive_and_snapshot_pins_the_head() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange(&server, &issuer, "subject-a", "nonce-a", ORG_A);
    let a_token = access(&a);

    let channel = create_channel(&server, &a_token);
    let channel_id = channel["channel_id"].as_str().expect("channel id");
    let agent_id = channel["agent_id"].as_str().expect("agent id");
    let session_id = create_session(&server, &a_token, channel_id, agent_id);

    for index in 0..3 {
        publish_question(
            &server,
            &a_token,
            channel_id,
            &session_id,
            1,
            &format!("body-{index}"),
        );
    }

    let (status, page) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{page}");
    let events = page["events"].as_array().expect("events");
    assert!(!events.is_empty());
    let last = page["next_after_seq"].as_i64().expect("next");
    assert_eq!(last, events.last().unwrap()["seq"].as_i64().unwrap());
    assert_eq!(page["head_seq"].as_i64(), Some(last));
    assert_eq!(page["generation"].as_i64(), Some(1));
    assert_eq!(page["visible_from_seq"].as_i64(), Some(1));
    assert_eq!(page["has_more"].as_bool(), Some(false));
    // F-044: pages publish the channel retention revision for trim fencing.
    assert_eq!(page["retention_revision"].as_i64(), Some(0));

    let published: Vec<&Value> = events
        .iter()
        .filter(|event| event["kind"] == "message_published")
        .collect();
    assert_eq!(published.len(), 3);
    for event in &published {
        assert!(event["event_id"].as_str().is_some());
        assert!(event["created_at"].as_str().is_some());
        let message = event["message"].as_object().expect("joined message");
        assert!(message["body"].as_str().unwrap().starts_with("body-"));
        assert_eq!(message["kind"].as_str(), Some("question"));
    }

    // Exclusive boundary: `after_seq = last` returns no event.
    let (status, empty) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq={last}"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{empty}");
    assert_eq!(empty["events"].as_array().unwrap().len(), 0);
    assert_eq!(empty["next_after_seq"].as_i64(), Some(last));

    // Snapshot: the first call pins the head and returns messages up to it.
    let (status, snapshot) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/snapshot"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{snapshot}");
    let head = snapshot["snapshot_head"].as_i64().expect("snapshot head");
    assert_eq!(head, last);
    assert_eq!(snapshot["phase"].as_str(), Some("open"));
    assert_eq!(snapshot["messages"].as_array().unwrap().len(), 3);
    let next = snapshot["next_after_seq"].as_i64().expect("snapshot next");
    assert_eq!(snapshot["has_more"].as_bool(), Some(false));
    assert_eq!(snapshot["retention_revision"].as_i64(), Some(0));

    // Passing the pinned head back returns the same head and no duplicate.
    let (status, again) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/snapshot?snapshot_head={head}&after_seq={next}"),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["snapshot_head"].as_i64(), Some(head));
    assert_eq!(again["messages"].as_array().unwrap().len(), 0);

    // A stale generation is a 409.
    let (status, stale) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/snapshot?generation=9"),
        Some(&a_token),
    );
    assert_eq!(status, 409, "{stale}");
    assert_eq!(stale["error"]["code"].as_str(), Some("stale_generation"));

    // Bad query values are 400.
    let (status, invalid) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=many"),
        Some(&a_token),
    );
    assert_eq!(status, 400, "{invalid}");
    assert_eq!(invalid["error"]["code"].as_str(), Some("invalid_request"));

    // Cross-tenant parity: another organisation sees the uniform 404.
    let b = exchange(&server, &issuer, "subject-b", "nonce-b", ORG_B);
    let b_token = access(&b);
    for path in [
        format!("/v1/channels/{channel_id}/events"),
        format!("/v1/channels/{channel_id}/snapshot"),
    ] {
        let (status, missing) = get(server.address, &path, Some(&b_token));
        assert_eq!(status, 404, "{path}: {missing}");
        assert_eq!(missing["error"]["code"].as_str(), Some("not_found"));
    }
}

/// Insert one synthetic message and its `message_published` event directly.
/// Used only for a body whose escaped JSON exceeds the documented request cap.
fn seed_escaped_message(server: &TestServer, channel_id: &str, agent_id: &str, body: &str) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("busy timeout");
    let transaction = connection
        .unchecked_transaction()
        .expect("write transaction");
    let head: i64 = transaction
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("head");
    let message_id = uuid::Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body, created_at)
             VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, 'escaped', ?4,
                     '2026-01-01T00:00:00Z')",
            rusqlite::params![channel_id, message_id, agent_id, body],
        )
        .expect("message");
    transaction
        .execute(
            "INSERT INTO events
             (channel_id, seq, event_id, kind, actor_account_id, actor_device_id,
              actor_agent_id, actor_session_id, actor_username, actor_hostname,
              actor_agent_name, payload, created_at)
             VALUES (?1, ?2, ?3, 'message_published', 'account-synthetic',
                     'device-synthetic', ?4, 'session-synthetic', 'synthetic-user',
                     'host-synthetic', 'infra', ?5, '2026-01-01T00:00:00Z')",
            rusqlite::params![
                channel_id,
                head + 1,
                uuid::Uuid::new_v4().to_string(),
                agent_id,
                json!({"message_id": message_id}).to_string()
            ],
        )
        .expect("event");
    transaction
        .execute(
            "UPDATE channels SET head_seq = ?2 WHERE channel_id = ?1",
            rusqlite::params![channel_id, head + 1],
        )
        .expect("head");
    transaction.commit().expect("commit");
}

/// The page bound is applied to the serialized JSON the client receives, not
/// raw content bytes: one maximal escaped body always fits, and a channel of
/// many medium messages spans several pages that all ingest without a gap.
#[test]
fn pages_are_serialized_bounded_and_a_maximal_escaped_message_fits() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange(&server, &issuer, "subject-a", "nonce-a", ORG_A);
    let token = access(&a);
    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session_id = create_session(&server, &token, &channel_id, &agent_id);

    let medium = "m".repeat(60_000);
    for _ in 0..12 {
        publish_question(&server, &token, &channel_id, &session_id, 1, &medium);
    }
    // A maximal body of control characters escapes to about 384 KiB in JSON,
    // beyond the 128 KiB request cap, so the synthetic message is written
    // directly into the disposable server database. It is still a real server
    // read on the next fetch.
    let escaped = "\u{1}".repeat(65_536);
    seed_escaped_message(&server, &channel_id, &agent_id, &escaped);

    let mut seen: Vec<String> = Vec::new();
    let mut after = 0i64;
    let mut escaped_seen = false;
    loop {
        let (status, page) = get(
            server.address,
            &format!("/v1/channels/{channel_id}/events?after_seq={after}"),
            Some(&token),
        );
        assert_eq!(status, 200, "{page}");
        let serialized = serde_json::to_string(&page).expect("serialize the page");
        assert!(
            serialized.len() <= 1024 * 1024,
            "a page stays under the client cap: {} bytes",
            serialized.len()
        );
        assert_eq!(page["limit"].as_u64(), Some(100));
        for event in page["events"].as_array().expect("events") {
            if event["kind"].as_str() != Some("message_published") {
                continue;
            }
            let message = event["message"].as_object().expect("joined message");
            let body = message["body"].as_str().expect("body");
            if body.chars().count() == 65_536 {
                escaped_seen = true;
                assert_eq!(body.chars().next(), Some('\u{1}'));
            }
            seen.push(
                message["message_id"]
                    .as_str()
                    .expect("message id")
                    .to_owned(),
            );
        }
        let next = page["next_after_seq"].as_i64().expect("next");
        if page["has_more"].as_bool() != Some(true) {
            break;
        }
        assert!(next > after, "a page must advance: {after} -> {next}");
        after = next;
    }
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen.len(),
        13,
        "every message appears once across the pages"
    );
    assert!(escaped_seen, "the maximal escaped message is included");

    // The fixed-head snapshot uses the same bound and attribution.
    let mut snapshot_head: Option<i64> = None;
    let mut after = 0i64;
    let mut rebuilt: Vec<String> = Vec::new();
    loop {
        let path = match snapshot_head {
            Some(head) => {
                format!("/v1/channels/{channel_id}/snapshot?snapshot_head={head}&after_seq={after}")
            }
            None => format!("/v1/channels/{channel_id}/snapshot"),
        };
        let (status, page) = get(server.address, &path, Some(&token));
        assert_eq!(status, 200, "{page}");
        let serialized = serde_json::to_string(&page).expect("serialize the snapshot");
        assert!(
            serialized.len() <= 1024 * 1024,
            "a snapshot page stays under the client cap: {} bytes",
            serialized.len()
        );
        let head = page["snapshot_head"].as_i64().expect("snapshot head");
        match snapshot_head {
            None => snapshot_head = Some(head),
            Some(pinned) => assert_eq!(head, pinned, "the snapshot head stays pinned"),
        }
        for message in page["messages"].as_array().expect("messages") {
            assert!(
                message["seq"].as_i64().is_some(),
                "a snapshot message carries its channel sequence"
            );
            assert!(
                message["attribution"]["account_id"].as_str().is_some(),
                "a snapshot message carries attribution"
            );
            rebuilt.push(
                message["message_id"]
                    .as_str()
                    .expect("message id")
                    .to_owned(),
            );
        }
        if page["has_more"].as_bool() != Some(true) {
            break;
        }
        after = page["next_after_seq"].as_i64().expect("next");
    }
    rebuilt.sort();
    rebuilt.dedup();
    assert_eq!(
        rebuilt.len(),
        13,
        "the snapshot rebuilds every message exactly once"
    );

    let _ = server.stop_gracefully();
}
