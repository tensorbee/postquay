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

fn backup_restore(config: &Path, set: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "backup",
            "restore",
            "--config",
            config.to_str().expect("config path"),
            "--set",
            set.to_str().expect("set path"),
            // The fixture has no purge; it restores with the explicit
            // acknowledgement instead of a separate deletion log (F-042).
            "--no-independent-deletions",
            "--json",
        ])
        .output()
        .expect("run backup restore")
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
    assert_eq!(device_cursor, restored_head + 2);

    let (replacement_dir, restored_config, restored_data) = replacement_host(&issuer);
    let restored = backup_restore(&restored_config, &set);
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    assert_eq!(
        envelope(&restored)["data"]["deletions_independent"].as_bool(),
        Some(false),
        "the fixture records the explicit no-independent-deletions override"
    );
    let restored_server = TestServer::start(&restored_config, replacement_dir);
    wait_until_ready(restored_server.address);
    assert_eq!(
        restored_server.readiness["deletions_applied"].as_u64(),
        Some(0),
        "an available empty log applies zero records: {}",
        restored_server.readiness
    );
    assert_eq!(
        restored_server.readiness["deletions_unverified"].as_bool(),
        Some(false)
    );
    assert!(restored_data.join("deletions-applied.jsonl").is_file());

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
