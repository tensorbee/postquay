//! F-042 restore regression signal on the real `postquay serve` and
//! `postquay backup` binaries.
//!
//! A device that synced to a head above a restored server must see the lower
//! head and generation, then rebuild from the restored snapshot and ingest the
//! server's new messages that reuse sequence numbers the device had already
//! passed. Synthetic accounts and disposable databases only. Time is never
//! overridden; the restore drill is local (S5-O1).

mod support;

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, post, private_tempdir, wait_until_ready,
};

const ORG: &str = "99999999-9999-4999-8999-999999999999";

fn start(issuer: &TestIssuer) -> (TestServer, PathBuf) {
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
    (server, config)
}

fn replacement_host(issuer: &TestIssuer) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let directory = private_tempdir();
    let data_dir = directory.path().join("restored-data");
    let config = directory.path().join("server.toml");
    let seeds = [OrganisationSeed {
        id: ORG,
        name: "Synthetic",
        bootstrap_subject: "subject-a",
    }];
    std::fs::write(
        &config,
        config_text(&data_dir, "127.0.0.1:0", issuer.issuer(), &seeds),
    )
    .expect("write restored config");
    (directory, config, data_dir)
}

fn exchange(server: &TestServer, issuer: &TestIssuer) -> Value {
    let token = issuer.browser_token("subject-a", "nonce-regression");
    let (status, value) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "id_token": token,
            "flow": "browser",
            "nonce": "nonce-regression",
            "organisation_id": ORG,
            "device": {"hostname_label": "synthetic-regression", "platform": "linux"},
        }),
        None,
    );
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
    let (status, body) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
        Some(token),
    );
    assert_eq!(status, 201, "session creation failed: {body}");
    body["session_id"].as_str().expect("session id").to_owned()
}

fn publish(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    body: &str,
) -> Value {
    let (status, published) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session_id,
            "kind": "status",
            "subject": "synthetic status",
            "body": body,
        }),
        Some(token),
    );
    assert_eq!(status, 201, "publish failed: {published}");
    published
}

fn backup_create(config: &Path, output: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "backup",
            "create",
            "--config",
            config.to_str().expect("config path"),
            "--output",
            output.to_str().expect("output path"),
            "--json",
        ])
        .output()
        .expect("run backup create")
}

fn backup_restore(config: &Path, set: &Path, deletions: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.args([
        "backup",
        "restore",
        "--config",
        config.to_str().expect("config path"),
        "--set",
        set.to_str().expect("set path"),
    ]);
    match deletions {
        Some(path) => {
            command.args(["--deletions", path.to_str().expect("deletions path")]);
        }
        None => {
            // The fixture has no purge; it restores with the explicit
            // acknowledgement instead of a separate deletion log (F-042).
            command.arg("--no-independent-deletions");
        }
    }
    command.arg("--json");
    command.output().expect("run backup restore")
}

fn history_preview(server: &TestServer, token: &str, channel_id: &str) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/history/preview"),
        &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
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

fn wait_for_trim(server: &TestServer, token: &str, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (status, body) = get(
            server.address,
            &format!("/v1/admin/jobs/{job_id}"),
            Some(token),
        );
        assert_eq!(status, 200, "{body}");
        if matches!(body["phase"].as_str(), Some("completed") | Some("failed")) {
            assert_eq!(body["phase"].as_str(), Some("completed"), "{body}");
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "the trim job did not finish: {body}"
        );
        sleep(Duration::from_millis(25));
    }
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn created_set(output: &Output) -> PathBuf {
    let envelope = envelope(output);
    assert_eq!(envelope["ok"].as_bool(), Some(true), "{envelope}");
    PathBuf::from(
        envelope["data"]["set"]
            .as_str()
            .expect("set path in the envelope"),
    )
}

#[test]
fn a_restored_server_reports_a_lower_head_and_replays_reused_sequences_once() {
    let issuer = TestIssuer::start();
    let (server, config) = start(&issuer);
    let admin = exchange(&server, &issuer);
    let token = access(&admin);
    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    for index in 1..=5 {
        publish(
            &server,
            &token,
            &channel_id,
            &session,
            &format!("before backup {index}"),
        );
    }

    // The backup pins the head at the moment it runs.
    let output_dir = private_tempdir();
    let set = created_set(&backup_create(&config, output_dir.path()));
    let (status, page) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0"),
        Some(&token),
    );
    assert_eq!(status, 200, "{page}");
    let restored_head = page["head_seq"].as_i64().expect("live head");
    assert!(restored_head >= 5, "the pinned head covers the messages");

    // A server trim after the backup retires every status thread. The post-trim
    // backup carries the content-free retirement records the restore needs.
    let (status, preview) = history_preview(&server, &token, &channel_id);
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["counts"]["threads"].as_i64(), Some(5));
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
    let (status, request) = trim_request(
        &server,
        &token,
        &channel_id,
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{request}");
    let job_id = request["job_id"].as_str().expect("job id").to_owned();
    wait_for_trim(&server, &token, &job_id);
    let post_output_dir = private_tempdir();
    let post_set = created_set(&backup_create(&config, post_output_dir.path()));
    let post_manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(post_set.join("manifest.json")).expect("post manifest"),
    )
    .expect("parse post manifest");
    assert_eq!(post_manifest["deletions_count"].as_u64(), Some(5));

    // The live server then advances two sequences above the restored head.
    for index in 6..=7 {
        publish(
            &server,
            &token,
            &channel_id,
            &session,
            &format!("after backup {index}"),
        );
    }
    let (status, page) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0"),
        Some(&token),
    );
    assert_eq!(status, 200, "{page}");
    let device_cursor = page["head_seq"].as_i64().expect("live head");
    assert_eq!(
        device_cursor,
        restored_head + 3,
        "the trim event and two publishes advance the live head"
    );

    let (replacement_dir, restored_config, restored_data) = replacement_host(&issuer);
    let restored = backup_restore(
        &restored_config,
        &set,
        Some(&post_set.join("deletions.jsonl")),
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    assert_eq!(
        envelope(&restored)["data"]["deletions_independent"].as_bool(),
        Some(true),
        "the separately replicated log is merged"
    );
    let restored_server = TestServer::start(&restored_config, replacement_dir);
    wait_until_ready(restored_server.address);
    assert_eq!(
        restored_server.readiness["deletions_applied"].as_u64(),
        Some(5),
        "every retirement is applied before serving: {}",
        restored_server.readiness
    );
    assert_eq!(
        restored_server.readiness["deletions_unverified"].as_bool(),
        Some(false)
    );
    assert!(restored_data.join("deletions-applied.jsonl").is_file());

    // The restored server serves no retired content and publishes the exact
    // retirement records to a reconnecting device.
    let database = restored_data.join("server.sqlite3");
    let messages: i64 = rusqlite::Connection::open(&database)
        .expect("open restored database")
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("message count");
    assert_eq!(messages, 0, "the retired threads are gone");
    let retirements: i64 = rusqlite::Connection::open(&database)
        .expect("open restored database")
        .query_row(
            "SELECT COUNT(*) FROM message_retirements WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("retirement count");
    assert_eq!(retirements, 5);
    let (status, feed) = get(
        restored_server.address,
        &format!("/v1/channels/{channel_id}/retirements?after_revision=0"),
        Some(&token),
    );
    assert_eq!(status, 200, "{feed}");
    assert_eq!(feed["records"].as_array().map(Vec::len), Some(5));
    assert_eq!(feed["has_more"].as_bool(), Some(false));
    assert!(
        !feed.to_string().contains("before backup"),
        "the feed carries no content: {feed}"
    );

    // A device at the later cursor sees the restored head: a regression, not a
    // duplicate.
    let (status, page) = get(
        restored_server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq={device_cursor}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["head_seq"].as_i64(), Some(restored_head));
    assert!(
        page["head_seq"].as_i64().unwrap_or(0) < device_cursor,
        "the restored head is below the device cursor: {page}"
    );
    assert_eq!(page["generation"].as_i64(), Some(1));
    assert_eq!(page["events"].as_array().map(Vec::len), Some(0));

    // The fixed-head snapshot likewise reports the lower head.
    let (status, snapshot) = get(
        restored_server.address,
        &format!("/v1/channels/{channel_id}/snapshot?after_seq={device_cursor}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{snapshot}");
    assert_eq!(snapshot["snapshot_head"].as_i64(), Some(restored_head));
    assert!(
        snapshot["messages"].as_array().map(Vec::len) == Some(0),
        "nothing exists above the restored head: {snapshot}"
    );

    // The restored server appends a new message at a sequence the device had
    // already passed. Replaying from the restored head delivers it once, and
    // the discarded timeline is gone.
    let restored_session = create_session(&restored_server, &token, &channel_id, &agent_id);
    let published = publish(
        &restored_server,
        &token,
        &channel_id,
        &restored_session,
        "delivered after the rebuild",
    );
    let new_seq = published["seq"].as_i64().expect("published sequence");
    assert!(
        new_seq > restored_head && new_seq <= device_cursor,
        "the new message reuses a sequence the device already passed: {new_seq}"
    );
    let (status, page) = get(
        restored_server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq={restored_head}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{page}");
    let events = page["events"].as_array().expect("events");
    let delivered: Vec<&Value> = events
        .iter()
        .filter(|event| event["message"]["body"].as_str() == Some("delivered after the rebuild"))
        .collect();
    assert_eq!(
        delivered.len(),
        1,
        "the reused sequence is delivered exactly once: {page}"
    );
    assert_eq!(delivered[0]["seq"].as_i64(), Some(new_seq));
    assert!(
        !page.to_string().contains("after backup 6"),
        "the discarded timeline is gone: {page}"
    );
}
