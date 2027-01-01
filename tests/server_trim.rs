//! F-046 authorised server history trim on the real `postquay serve` binary.
//!
//! Synthetic accounts, devices, one-use invites and a disposable
//! temporary database only. No real identity provider, channel, message,
//! backup or credential is contacted. A stopped-server SQLite fixture edit
//! seeds a resumable job; time is never overridden in production code.

mod support;

use serde_json::{Value, json};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::server::{
    OrganisationSeed, TestServer, config_text, get, invite, post, private_tempdir, wait_until_ready,
};
use uuid::Uuid;

const ORG: &str = "88888888-8888-4888-8888-888888888888";
const ORG_TWO: &str = "89898989-8989-4898-8989-898989898989";

fn start(legal_hold: bool) -> TestServer {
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
    let mut text = config_text(directory.path(), "127.0.0.1:0", &seeds);
    if legal_hold {
        text.push_str("[lifecycle]\nlegal_hold = true\n");
    }
    std::fs::write(&config, text).expect("write config");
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

fn trim_request(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/history/trim"),
        body,
        Some(token),
    )
}

fn job_status(server: &TestServer, token: &str, job_id: &str) -> (u16, Value) {
    get(
        server.address,
        &format!("/v1/admin/jobs/{job_id}"),
        Some(token),
    )
}

fn cancel_job(server: &TestServer, token: &str, job_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/jobs/{job_id}/cancel"),
        body,
        Some(token),
    )
}

/// Change somebody's role while the server runs: a restart would make its first
/// administrator one again.
fn set_role(server: &TestServer, role: &str) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("wait for the server");
    for table in ["org_memberships", "channel_memberships"] {
        connection
            .execute(&format!("UPDATE {table} SET role = ?1"), [role])
            .expect("role");
    }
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

fn wait_for_terminal(server: &TestServer, token: &str, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, body) = job_status(server, token, job_id);
        assert_eq!(status, 200, "{body}");
        let phase = body["phase"].as_str().unwrap_or_default();
        if matches!(phase, "completed" | "failed" | "cancelled") {
            return body;
        }
        if Instant::now() >= deadline {
            panic!("trim job did not reach a terminal phase: {body}");
        }
        sleep(Duration::from_millis(25));
    }
}

fn count(server: &TestServer, sql: &str, channel_id: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(sql, rusqlite::params![channel_id], |row| row.get(0))
        .expect("count")
}

#[test]
fn a_server_trim_retires_content_and_keeps_content_free_records() {
    let server = start(false);
    let admin = exchange(&server, "subject-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &admin_agent);

    let mut message_ids = Vec::new();
    for (subject, body) in [
        ("synthetic subject one", "synthetic body one"),
        ("synthetic subject two", "synthetic body two"),
    ] {
        let message_id = Uuid::new_v4().to_string();
        let operation_id = Uuid::new_v4().to_string();
        let (status, published) = publish(
            &server,
            &admin_token,
            &channel_id,
            &json!({
                "message_id": message_id,
                "operation_id": operation_id,
                "generation": 1,
                "session_id": session,
                "kind": "status",
                "subject": subject,
                "body": body,
            }),
        );
        assert_eq!(status, 201, "{published}");
        message_ids.push((message_id, operation_id, subject, body));
    }

    let (status, decision) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/decisions"),
        &json!({"session_id":session,"scope":"channel","input":{
            "action":"pin","operation_id":Uuid::new_v4().to_string(),
            "decision":"searchabletrim marker for decision","source_thread":message_ids[0].0,
        }}),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{decision}");
    let index_count = || -> i64 {
        support::server::open_db(server.database()).query_row(
            "SELECT count(*) FROM fleet_audit_text WHERE fleet_audit_text MATCH 'synthetic OR searchabletrim'",
            [],
            |row| row.get(0),
        ).expect("indexed fixture rows")
    };
    assert_eq!(index_count(), 3);

    let (status, preview) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["empty"].as_bool(), Some(false));
    assert_eq!(preview["counts"]["threads"].as_i64(), Some(2));
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
    assert_eq!(phrase, format!("TRIM pilot {} 2", &channel_id[..8]));

    // A wrong phrase writes nothing.
    let (status, body) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": "TRIM pilot 00000000 2",
        }),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"]["code"].as_str(),
        Some("confirmation_required")
    );

    // A body carrying an agent session is refused before any lookup (S8-R12).
    let (status, body) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
            "session_id": session,
        }),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operator_forbidden"));

    // A second organisation sees the uniform 404.
    let other = exchange(&server, "subject-e", "other-host", ORG_TWO);
    let (status, body) = trim_request(
        &server,
        &access(&other),
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 404, "{body}");

    // The correct phrase binds the ticket and records a job.
    let (status, request) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{request}");
    assert_eq!(request["phase"].as_str(), Some("requested"));
    let job_id = request["job_id"].as_str().expect("job id").to_owned();

    // A consumed ticket is refused even while the job runs.
    let (status, body) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(body["reason"].as_str(), Some("consumed"));

    let terminal = wait_for_terminal(&server, &admin_token, &job_id);
    assert_eq!(terminal["phase"].as_str(), Some("completed"), "{terminal}");
    assert_eq!(terminal["kind"].as_str(), Some("trim"));
    assert_eq!(terminal["outcome"].as_str(), Some("completed"));
    assert_eq!(terminal["committed"]["threads"].as_i64(), Some(2));
    assert_eq!(terminal["committed"]["messages"].as_i64(), Some(2));
    assert_eq!(index_count(), 0);
    let (status, reply) = post(
        server.address,
        "/v1/projects/fleet",
        &json!({"action":"audit","input":{"kind":"export","thread_id":message_ids[0].0}}),
        Some(&admin_token),
    );
    assert_eq!(status, 404, "{reply}");

    assert_eq!(terminal["report"]["live_rows"].as_i64(), Some(0));
    assert_eq!(
        terminal["report"]["offline_copies"].as_str(),
        Some("unknown")
    );
    assert_eq!(terminal["report"]["backups"].as_str(), Some("unknown"));
    assert_eq!(terminal["report"]["snapshots"].as_str(), Some("unknown"));

    // Retired bodies, subjects and attachments are gone; receipts and the
    // retention revision survive. The revision advances once.
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            &channel_id
        ),
        0
    );
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM message_retirements WHERE channel_id = ?1",
            &channel_id
        ),
        2
    );
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM message_receipts WHERE channel_id = ?1",
            &channel_id
        ),
        2
    );
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM events WHERE channel_id = ?1 AND kind = 'history_retired'",
            &channel_id
        ),
        1
    );
    let revision: i64 = {
        let connection = support::server::open_db(server.database());
        connection
            .query_row(
                "SELECT revision FROM channel_retention WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("revision")
    };
    assert_eq!(revision, 1);
    // Every retirement row carries the revision this job published, so a
    // device at revision N sees the job that moved the channel to N+1.
    let retirement_revisions: Vec<i64> = {
        let connection = support::server::open_db(server.database());
        let mut statement = connection
            .prepare(
                "SELECT retention_revision FROM message_retirements
                 WHERE channel_id = ?1 ORDER BY message_id",
            )
            .expect("retirement revisions");
        statement
            .query_map(rusqlite::params![channel_id], |row| row.get(0))
            .expect("rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("revisions")
    };
    assert_eq!(retirement_revisions, vec![1, 1]);
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM retention_audit WHERE channel_id = ?1 AND action = 'trim_complete'",
            &channel_id
        ),
        1
    );

    // The events page never drops the sequence and carries a content-free
    // marker; current clients ingest it without failing (S8-R8).
    let (status, page) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0"),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{page}");
    let events = page["events"].as_array().expect("events");
    let published: Vec<&Value> = events
        .iter()
        .filter(|event| event["kind"].as_str() == Some("message_published"))
        .collect();
    assert_eq!(published.len(), 2, "{page}");
    for event in &published {
        let message = &event["message"];
        assert_eq!(message["retired"].as_bool(), Some(true), "{event}");
        assert_eq!(message["body"].as_str(), Some(""), "{event}");
        assert_eq!(message["subject"].as_str(), Some(""), "{event}");
        assert_eq!(message["attachments"].as_array().map(Vec::len), Some(0));
        assert!(event["seq"].as_i64().unwrap_or(0) > 0);
    }
    assert_eq!(page["retention_revision"].as_i64(), Some(1));

    // The snapshot carries the same marker and no error.
    let (status, snapshot) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/snapshot?after_seq=0"),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{snapshot}");
    let messages = snapshot["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2, "{snapshot}");
    for message in messages {
        assert_eq!(message["retired"].as_bool(), Some(true), "{snapshot}");
        assert_eq!(message["body"].as_str(), Some(""));
    }

    // A reply to a retired parent is `thread_retired` and writes nothing.
    let (status, body) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": Uuid::new_v4().to_string(),
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session,
            "kind": "answer",
            "reply_to": message_ids[0].0,
            "body": "synthetic late reply",
        }),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("thread_retired"));
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            &channel_id
        ),
        0,
        "the refused reply writes nothing"
    );

    // A new operation reusing a retired message ID is `operation_conflict`.
    let (status, body) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": message_ids[0].0,
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session,
            "kind": "status",
            "subject": "reused",
            "body": "reused",
        }),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operation_conflict"));

    // A byte-identical replay settles from the surviving receipt.
    let (message_id, operation_id, subject, body_text) = &message_ids[0];
    let (status, replay) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": message_id,
            "operation_id": operation_id,
            "generation": 1,
            "session_id": session,
            "kind": "status",
            "subject": subject,
            "body": body_text,
        }),
    );
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["replayed"].as_bool(), Some(true));

    let _ = server.stop_gracefully();
}

#[test]
fn stale_previews_and_a_second_job_are_refused() {
    let server = start(false);
    let admin = exchange(&server, "subject-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &admin_agent);

    let mut message_ids = Vec::new();
    for _ in 0..2 {
        let message_id = Uuid::new_v4().to_string();
        let (status, published) = publish(
            &server,
            &admin_token,
            &channel_id,
            &json!({
                "message_id": message_id,
                "operation_id": Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": session,
                "kind": "status",
                "subject": "synthetic",
                "body": "synthetic",
            }),
        );
        assert_eq!(status, 201, "{published}");
        message_ids.push(message_id);
    }

    // Expired: the ticket is edited to a past expiry on a stopped server.
    let (status, preview) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 200, "{preview}");
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
    let expired_id = preview_id.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE retention_previews SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE preview_id = ?1",
                rusqlite::params![expired_id],
            )
            .expect("expire preview");
    });
    let (status, body) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(body["reason"].as_str(), Some("expired"));

    // Candidate changed: an active claim makes a previously eligible thread
    // ineligible after the preview, so the recomputed digest differs.
    let (status, preview) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 200, "{preview}");
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
    let claimed = message_ids[0].clone();
    let claim_channel = channel_id.clone();
    let claim_agent = admin_agent.clone();
    let claim_session = session.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "INSERT INTO claims
                 (channel_id, message_id, lease_id, holder_agent_id, session_id,
                  device_id, fencing, state, granted_at, expires_at)
                 SELECT ?1, ?2, ?3, ?4, ?5, cm.device_id, 1, 'active',
                        '2026-01-01T00:00:00Z', '2030-01-01T00:00:00Z'
                 FROM channel_memberships cm
                 WHERE cm.channel_id = ?1 AND cm.agent_id = ?4
                 LIMIT 1",
                rusqlite::params![
                    claim_channel,
                    claimed,
                    Uuid::new_v4().to_string(),
                    claim_agent,
                    claim_session
                ],
            )
            .expect("seed claim");
    });
    let (status, body) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(body["reason"].as_str(), Some("candidate_changed"));

    // Revision changed: another committed job advanced the revision.
    let (status, preview) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 200, "{preview}");
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
    let stale_id = preview_id.clone();
    let server = restart_with(server, move |connection| {
        // The revision bump targets the channel through the preview row.
        connection
            .execute(
                "UPDATE channel_retention
                 SET revision = revision + 1
                 WHERE channel_id = (SELECT channel_id FROM retention_previews WHERE preview_id = ?1)",
                rusqlite::params![stale_id],
            )
            .expect("bump revision");
    });
    let (status, body) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(body["reason"].as_str(), Some("revision_changed"));

    // A fresh preview and job succeed; the `trim_in_progress` refusal for a
    // second request is covered deterministically by the engine unit test.
    let (status, preview) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 200, "{preview}");
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
    let (status, request) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{request}");
    let job_id = request["job_id"].as_str().expect("job id").to_owned();

    let terminal = wait_for_terminal(&server, &admin_token, &job_id);
    assert_eq!(terminal["phase"].as_str(), Some("completed"), "{terminal}");
    let _ = server.stop_gracefully();
}

#[test]
fn legal_hold_blocks_a_trim_request() {
    let server = start(true);
    let admin = exchange(&server, "subject-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();

    let (status, preview) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 409, "{preview}");
    assert_eq!(preview["error"]["code"].as_str(), Some("retention_blocked"));
    assert_eq!(preview["reason"].as_str(), Some("legal_hold"));

    // A trim request is blocked before the ticket is even loaded, so any
    // well-formed preview ID answers `retention_blocked`.
    let (status, body) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": Uuid::new_v4().to_string(),
            "confirm": "TRIM pilot 00000000 0",
        }),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("retention_blocked"));
    assert_eq!(body["reason"].as_str(), Some("legal_hold"));
    let _ = server.stop_gracefully();
}

#[test]
fn a_restart_resumes_a_retiring_job_without_a_second_event() {
    let server = start(false);
    let admin = exchange(&server, "subject-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &admin_agent);

    let message_id = Uuid::new_v4().to_string();
    let (status, published) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": message_id,
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session,
            "kind": "status",
            "subject": "resume",
            "body": "resume",
        }),
    );
    assert_eq!(status, 201, "{published}");

    // Seed a job stopped mid-`retiring` exactly as a crash would leave it.
    let job_id = Uuid::new_v4().to_string();
    let channel = channel_id.clone();
    let thread = message_id.clone();
    let seed_job = job_id.clone();
    let server = restart_with(server, move |connection| {
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("org");
        let account_id: String = connection
            .query_row(
                "SELECT m.account_id
                 FROM org_memberships m
                 JOIN channels c ON c.org_id = m.org_id
                 WHERE c.channel_id = ?1 AND m.role = 'admin'
                   AND m.kind = 'human' AND m.state = 'active'
                 LIMIT 1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("admin account");
        let head: i64 = connection
            .query_row(
                "SELECT head_seq FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("head");
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, 'operator', ?4, 1, 0,
                         '2030-01-01T00:00:00Z', ?5,
                         'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                         'retiring', '{\"phase\":\"retiring\",\"retired\":0,\"skipped\":0}',
                         '{}', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         NULL, NULL, NULL)",
                rusqlite::params![seed_job, channel, org_id, account_id, head],
            )
            .expect("seed job");
        connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, 0, 'pending', NULL)",
                rusqlite::params![seed_job, thread],
            )
            .expect("seed item");
    });

    let terminal = wait_for_terminal(&server, &admin_token, &job_id);
    assert_eq!(terminal["phase"].as_str(), Some("completed"), "{terminal}");
    assert_eq!(terminal["committed"]["threads"].as_i64(), Some(1));
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            &channel_id
        ),
        0
    );
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM events WHERE channel_id = ?1 AND kind = 'history_retired'",
            &channel_id
        ),
        1
    );

    // A second restart does not append a second event or bump again.
    let server = restart_with(server, |_connection| {});
    sleep(Duration::from_millis(200));
    assert_eq!(
        count(
            &server,
            "SELECT COUNT(*) FROM events WHERE channel_id = ?1 AND kind = 'history_retired'",
            &channel_id
        ),
        1
    );
    let revision: i64 = {
        let connection = support::server::open_db(server.database());
        connection
            .query_row(
                "SELECT revision FROM channel_retention WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("revision")
    };
    assert_eq!(revision, 1);
    let _ = server.stop_gracefully();
}

#[test]
fn a_terminal_trim_job_cannot_be_cancelled() {
    let server = start(false);
    let admin = exchange(&server, "subject-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &admin_agent);

    let (status, published) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": Uuid::new_v4().to_string(),
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session,
            "kind": "status",
            "subject": "cancel",
            "body": "cancel",
        }),
    );
    assert_eq!(status, 201, "{published}");

    let (status, preview) = history_preview(
        &server,
        &admin_token,
        &channel_id,
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, 200, "{preview}");
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
    let (status, request) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{request}");
    let job_id = request["job_id"].as_str().expect("job id").to_owned();
    let terminal = wait_for_terminal(&server, &admin_token, &job_id);
    assert_eq!(terminal["phase"].as_str(), Some("completed"));

    // A completed job is `job_not_cancellable`; the cancel body has only an
    // operation ID.
    let (status, body) = cancel_job(
        &server,
        &admin_token,
        &job_id,
        &json!({"operation_id": Uuid::new_v4().to_string()}),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("job_not_cancellable"));

    // An unknown job is the uniform 404, and another organisation sees the
    // same 404 for a known job.
    let (status, body) = cancel_job(
        &server,
        &admin_token,
        &Uuid::new_v4().to_string(),
        &json!({"operation_id": Uuid::new_v4().to_string()}),
    );
    assert_eq!(status, 404, "{body}");
    let other = exchange(&server, "subject-e", "other-host", ORG_TWO);
    let (status, body) = cancel_job(
        &server,
        &access(&other),
        &job_id,
        &json!({"operation_id": Uuid::new_v4().to_string()}),
    );
    assert_eq!(status, 404, "{body}");

    // The status read carries no body, subject, name or path leakage.
    let (status, body) = job_status(&server, &admin_token, &job_id);
    assert_eq!(status, 200, "{body}");
    let text = body.to_string();
    assert!(!text.contains("cancel"));
    assert!(!text.contains("synthetic"));
    assert!(!text.contains("/tmp"));
    assert_eq!(body["kind"].as_str(), Some("trim"));

    // Who is a member of the channel and no administrator any more is told so
    // before anything about the job, and starts no other.
    set_role(&server, "member");
    let (status, body) = cancel_job(
        &server,
        &admin_token,
        &job_id,
        &json!({"operation_id": Uuid::new_v4().to_string()}),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("forbidden"));
    let (status, body) = trim_request(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("forbidden"));

    let _ = server.stop_gracefully();
}
