//! F-044 retention eligibility and preview on the real `postquay serve` binary.
//!
//! Synthetic accounts, devices, an in-process OIDC issuer and a disposable
//! temporary database only. No real identity provider, channel, message,
//! backup or credential is contacted. The tests prove strict boundaries, the
//! one-use ticket, the content-free audit and the admin/re-auth gates.

mod support;

use serde_json::{Value, json};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, post, private_tempdir, wait_until_ready,
};
use uuid::Uuid;

const ORG: &str = "77777777-7777-4777-8777-777777777777";
const ORG_TWO: &str = "78787878-7878-4878-8878-787878787878";

fn start(issuer: &TestIssuer, legal_hold: bool) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG,
            name: "Synthetic",
            bootstrap_subject: "subject-a",
        },
        OrganisationSeed {
            id: ORG_TWO,
            name: "Other",
            bootstrap_subject: "subject-e",
        },
    ];
    let mut text = config_text(directory.path(), "127.0.0.1:0", issuer.issuer(), &seeds);
    if legal_hold {
        text.push_str("[lifecycle]\nlegal_hold = true\n");
    }
    std::fs::write(&config, text).expect("write config");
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
    organisation: &str,
) -> Value {
    let token = issuer.browser_token(subject, nonce);
    let body = json!({
        "id_token": token,
        "flow": "browser",
        "nonce": nonce,
        "organisation_id": organisation,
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
    issuer: &TestIssuer,
    admin_token: &str,
    channel_id: &str,
    subject: &str,
    agent_name: &str,
    nonce: &str,
    hostname: &str,
) -> (String, String, String) {
    add_member(server, issuer, admin_token, subject);
    let value = exchange(server, issuer, subject, nonce, hostname, ORG);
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

fn history_preview(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    body: &Value,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/history/preview"),
        body,
        Some(token),
    )
}

fn restart_with(server: TestServer, edit: impl FnOnce(&rusqlite::Connection)) -> TestServer {
    let (status, _stderr, directory) = server.stop_keep_directory();
    assert_eq!(status.and_then(|status| status.code()), Some(0));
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
fn preview_refuses_agents_archived_channels_and_another_organisation() {
    let issuer = TestIssuer::start();
    let server = start(&issuer, false);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let generation = channel["generation"].as_i64().expect("generation");
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let admin_session = create_session(&server, &admin_token, &channel_id, &admin_agent);

    // A body carrying an agent session is refused before any lookup.
    let (status, body) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "scope": "server",
            "before": "2026-01-01T00:00:00Z",
            "session_id": admin_session,
        }),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operator_forbidden"));

    // A member who is not a channel admin is refused.
    let (member_token, _, _) = join(
        &server,
        &issuer,
        &admin_token,
        &channel_id,
        "subject-b",
        "helper",
        "nonce-b",
        "member-host",
    );
    let (status, body) = history_preview(
        &server,
        &member_token,
        &channel_id,
        &json!({"scope": "server", "before": "2026-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("forbidden"));

    // Another organisation sees the uniform 404.
    let other = exchange(
        &server,
        &issuer,
        "subject-e",
        "nonce-e",
        "other-host",
        ORG_TWO,
    );
    let (status, body) = history_preview(
        &server,
        &access(&other),
        &channel_id,
        &json!({"scope": "server", "before": "2026-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 404, "{body}");

    // An archived channel is not open for retention.
    let channel = channel_id.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE channel_lifecycle
                 SET phase = 'archived', archived_at = '2026-01-01T00:00:00Z',
                     restore_deadline = '2026-01-08T00:00:00Z',
                     archived_generation = ?2, preview_revision = 0,
                     updated_at = '2026-01-01T00:00:00Z'
                 WHERE channel_id = ?1",
                rusqlite::params![channel, generation],
            )
            .expect("archive fixture");
    });
    let (status, body) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2026-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("channel_not_open"));
    let _ = server.stop_gracefully();
}

#[test]
fn an_empty_preview_returns_no_ticket_and_pages_carry_the_revision() {
    let issuer = TestIssuer::start();
    let server = start(&issuer, false);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();

    let (status, body) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2026-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["empty"].as_bool(), Some(true));
    assert_eq!(body["preview_id"], Value::Null);
    assert_eq!(body["phrase"], Value::Null);
    assert_eq!(body["counts"]["threads"].as_i64(), Some(0));
    assert_eq!(body["retention_revision"].as_i64(), Some(0));
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let head: i64 = connection
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("head");
    assert_eq!(body["high_water_seq"].as_i64(), Some(head));

    let (status, events) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0"),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{events}");
    assert_eq!(events["retention_revision"].as_i64(), Some(0));
    let (status, snapshot) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/snapshot?after_seq=0"),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{snapshot}");
    assert_eq!(snapshot["retention_revision"].as_i64(), Some(0));

    // No preview or audit row was written for an empty candidate set.
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let previews: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_previews WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("preview count");
    let audits: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_audit WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("audit count");
    assert_eq!(previews, 0);
    assert_eq!(audits, 0);
    let _ = server.stop_gracefully();
}

#[test]
fn the_events_route_filters_one_thread_and_refuses_an_absent_one() {
    let issuer = TestIssuer::start();
    let server = start(&issuer, false);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &admin_agent);

    let first = Uuid::new_v4().to_string();
    let (status, published) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": first,
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session,
            "kind": "status",
            "subject": "first",
            "body": "first thread",
        }),
    );
    assert_eq!(status, 201, "{published}");
    let second = Uuid::new_v4().to_string();
    let (status, published) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": second,
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session,
            "kind": "status",
            "subject": "second",
            "body": "second thread",
        }),
    );
    assert_eq!(status, 201, "{published}");

    // The filter returns only the named thread and does not report more.
    let (status, page) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0&thread_id={first}"),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{page}");
    let events = page["events"].as_array().expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["message"]["message_id"].as_str(),
        Some(first.as_str())
    );
    assert_eq!(page["has_more"].as_bool(), Some(false));

    // An absent thread is the uniform content refusal, not an empty page.
    let (status, body) = get(
        server.address,
        &format!(
            "/v1/channels/{channel_id}/events?after_seq=0&thread_id={}",
            Uuid::new_v4()
        ),
        Some(&admin_token),
    );
    assert_eq!(status, 410, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("content_unavailable"));

    // A malformed filter is an invalid request.
    let (status, body) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0&thread_id=not-a-uuid"),
        Some(&admin_token),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("invalid_request"));

    let _ = server.stop_gracefully();
}

#[test]
fn a_resolved_thread_is_eligible_and_the_ticket_binds_it() {
    let issuer = TestIssuer::start();
    let server = start(&issuer, false);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let admin_account = account(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let admin_session = create_session(&server, &admin_token, &channel_id, &admin_agent);
    let (member_token, member_account, member_agent) = join(
        &server,
        &issuer,
        &admin_token,
        &channel_id,
        "subject-b",
        "helper",
        "nonce-b",
        "member-host",
    );
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);

    let question_id = Uuid::new_v4().to_string();
    let (status, question) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": question_id,
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": admin_session,
            "kind": "question",
            "recipient": "helper",
            "subject": "synthetic subject marker",
            "body": "synthetic body marker",
        }),
    );
    assert_eq!(status, 201, "{question}");

    let answer_id = Uuid::new_v4().to_string();
    let (status, answer) = publish(
        &server,
        &member_token,
        &channel_id,
        &json!({
            "message_id": answer_id,
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": member_session,
            "kind": "answer",
            "reply_to": question_id,
            "body": "synthetic answer marker",
        }),
    );
    assert_eq!(status, 201, "{answer}");

    let (status, resolution) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": Uuid::new_v4().to_string(),
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": admin_session,
            "kind": "resolution",
            "reply_to": question_id,
            "body": "synthetic resolution marker",
        }),
    );
    assert_eq!(status, 201, "{resolution}");

    // A stopped-server fixture edit marks the member's device as last seen
    // before the preview while the administrator's device keeps a current
    // presence. Messages keep their server-assigned commit time; a future cutoff
    // makes the synthetic thread eligible without rewriting an immutable row
    // (S7-R11, S8-R5).
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE devices SET last_seen_at = '2025-01-01T00:00:00Z'
                 WHERE account_id = ?1",
                rusqlite::params![member_account],
            )
            .expect("backdate the member device");
    });

    let (status, preview) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 200, "{preview}");
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let head: i64 = connection
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("head");
    assert_eq!(preview["empty"].as_bool(), Some(false));
    assert_eq!(preview["counts"]["threads"].as_i64(), Some(1));
    assert_eq!(preview["counts"]["messages"].as_i64(), Some(3));
    assert_eq!(preview["counts"]["attachments"].as_i64(), Some(0));
    assert_eq!(preview["cutoff"].as_str(), Some("2030-01-01T00:00:00Z"));
    assert_eq!(preview["high_water_seq"].as_i64(), Some(head));
    assert_eq!(preview["retention_revision"].as_i64(), Some(0));
    let expected_phrase = format!("TRIM pilot {} 1", &channel_id[..8]);
    assert_eq!(preview["phrase"].as_str(), Some(expected_phrase.as_str()));
    let preview_id = preview["preview_id"].as_str().expect("preview id");
    assert_eq!(preview_id.len(), 36);
    let digest = preview["digest"].as_str().expect("digest");
    assert_eq!(digest.len(), 64);
    assert_eq!(
        preview["expires_at"].as_str().map(|value| value.len()),
        Some(20)
    );
    let devices = preview["devices"].as_array().expect("devices");
    assert_eq!(devices.len(), 2, "{devices:?}");
    let unconfirmed = devices
        .iter()
        .filter(|device| device["unconfirmed"].as_bool() == Some(true))
        .count();
    let confirmed = devices
        .iter()
        .filter(|device| device["unconfirmed"].as_bool() == Some(false))
        .count();
    assert_eq!(unconfirmed, 1, "{devices:?}");
    assert_eq!(confirmed, 1, "{devices:?}");
    assert_eq!(preview["reasons"]["open"].as_i64(), Some(0));

    // The ticket binds the actor, channel, cutoff, high-water mark and digest;
    // the audit row is content-free.
    let (actor, scope, stored_cutoff, high_water, stored_digest, consumed): (
        String,
        String,
        String,
        i64,
        String,
        Option<String>,
    ) = connection
        .query_row(
            "SELECT actor_account_id, scope, cutoff, high_water_seq, eligible_digest, consumed_at
             FROM retention_previews WHERE preview_id = ?1",
            rusqlite::params![preview_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .expect("preview row");
    assert_eq!(actor, admin_account);
    assert_eq!(scope, "server");
    assert_eq!(stored_cutoff, "2030-01-01T00:00:00Z");
    assert_eq!(high_water, head);
    assert_eq!(stored_digest, digest);
    assert!(consumed.is_none());
    let (action, detail): (String, String) = connection
        .query_row(
            "SELECT action, detail_json FROM retention_audit WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("audit row");
    assert_eq!(action, "preview");
    for marker in [
        "synthetic subject marker",
        "synthetic body marker",
        "synthetic answer marker",
        "synthetic resolution marker",
        question_id.as_str(),
    ] {
        assert!(!detail.contains(marker), "audit carried content: {detail}");
    }
    let counts_json: String = connection
        .query_row(
            "SELECT counts_json FROM retention_previews WHERE preview_id = ?1",
            rusqlite::params![preview_id],
            |row| row.get(0),
        )
        .expect("counts json");
    assert!(!counts_json.contains(&question_id));
    let _ = server.stop_gracefully();
}

#[test]
fn a_workload_administrator_is_refused_on_preview_and_status() {
    let issuer = TestIssuer::start();
    let server = start(&issuer, false);
    let human = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let human_token = access(&human);

    // A workload organisation administrator is an active member with the admin
    // role but is not a human operator (S8-R4, S8-R12).
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "admin",
            "kind": "workload",
            "issuer": issuer.issuer(),
            "subject": "subject-w",
        }),
        Some(&human_token),
    );
    assert_eq!(status, 201, "{body}");
    let workload = exchange(
        &server,
        &issuer,
        "subject-w",
        "nonce-w",
        "workload-host",
        ORG,
    );
    let workload_token = access(&workload);

    let channel = create_channel(&server, &human_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();

    // A workload organisation administrator is refused before any channel
    // lookup that could reveal content, on both routes.
    let (status, body) = history_preview(
        &server,
        &workload_token,
        &channel_id,
        &json!({"scope": "server", "before": "2026-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operator_forbidden"));
    let (status, body) = get(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/retention"),
        Some(&workload_token),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operator_forbidden"));

    // A workload channel administrator is refused too. A workload account may
    // create a channel, so it becomes that channel's admin.
    let channel = create_channel(&server, &workload_token, "automation", "robot");
    let workload_channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let (status, body) = history_preview(
        &server,
        &workload_token,
        &workload_channel_id,
        &json!({"scope": "server", "before": "2026-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operator_forbidden"));
    let (status, body) = get(
        server.address,
        &format!("/v1/admin/channels/{workload_channel_id}/retention"),
        Some(&workload_token),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operator_forbidden"));

    // The refusals wrote no ticket and no audit row.
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let previews: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_previews WHERE channel_id IN (?1, ?2)",
            rusqlite::params![channel_id, workload_channel_id],
            |row| row.get(0),
        )
        .expect("preview count");
    let audits: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_audit WHERE channel_id IN (?1, ?2)",
            rusqlite::params![channel_id, workload_channel_id],
            |row| row.get(0),
        )
        .expect("audit count");
    assert_eq!(previews, 0);
    assert_eq!(audits, 0);
    let _ = server.stop_gracefully();
}

#[test]
fn legal_hold_blocks_the_preview_without_writing() {
    let issuer = TestIssuer::start();
    let server = start(&issuer, true);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();

    let (status, body) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2026-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("retention_blocked"));
    assert_eq!(body["reason"].as_str(), Some("legal_hold"));
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let previews: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_previews WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("preview count");
    assert_eq!(previews, 0);
    let _ = server.stop_gracefully();
}
