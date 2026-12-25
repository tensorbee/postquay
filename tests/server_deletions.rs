//! F-042 deletion records, backup reconciliation and reused-name acceptance on
//! the real `postquay serve` and `postquay backup` binaries.
//!
//! Synthetic accounts, an in-process OIDC issuer and disposable databases only.
//! Time passes only by editing a stopped server's SQLite fixture (S7-R11); no
//! production clock override exists. The restore drill is local and simulated
//! on a fresh temporary data directory and never contacts a paid host (S5-O1).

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

const ORG: &str = "77777777-7777-4777-8777-777777777777";

fn start(issuer: &TestIssuer) -> (TestServer, PathBuf) {
    start_with_orgs(
        issuer,
        &[OrganisationSeed {
            id: ORG,
            name: "Synthetic",
            bootstrap_subject: "subject-a",
        }],
    )
}

fn start_with_orgs(
    issuer: &TestIssuer,
    organisations: &[OrganisationSeed<'_>],
) -> (TestServer, PathBuf) {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    std::fs::write(
        &config,
        config_text(
            directory.path(),
            "127.0.0.1:0",
            issuer.issuer(),
            organisations,
        ),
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
    let token = issuer.browser_token("subject-a", "nonce-deletions");
    let (status, value) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "id_token": token,
            "flow": "browser",
            "nonce": "nonce-deletions",
            "organisation_id": ORG,
            "device": {"hostname_label": "synthetic-deletions", "platform": "linux"},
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

fn create_channel(server: &TestServer, token: &str, name: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/channels",
        &json!({"name": name, "agent": "infra"}),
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

fn publish_status(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    generation: i64,
    session_id: &str,
) {
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": generation,
            "session_id": session_id,
            "kind": "status",
            "subject": "synthetic status",
            "body": "synthetic content that must not survive a purge",
        }),
        Some(token),
    );
    assert_eq!(status, 201, "publish failed: {body}");
}

fn preview(server: &TestServer, token: &str, channel_id: &str, action: &str) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/preview"),
        &json!({"action": action}),
        Some(token),
    )
}

fn archive_channel(server: &TestServer, token: &str, channel_id: &str) -> Value {
    let (status, body) = preview(server, token, channel_id, "archive");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let confirm = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, archived) = post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/archive"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": ticket,
            "confirm": confirm,
        }),
        Some(token),
    );
    assert_eq!(status, 200, "{archived}");
    archived
}

fn purge(server: &TestServer, token: &str, channel_id: &str) -> Value {
    let (status, body) = preview(server, token, channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let confirm = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, requested) = post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/purge"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": ticket,
            "confirm": confirm,
        }),
        Some(token),
    );
    assert_eq!(status, 200, "{requested}");
    requested
}

fn wait_for_completed(server: &TestServer, token: &str, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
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
            "timed out waiting for the purge job: {body}"
        );
        sleep(Duration::from_millis(50));
    }
}

fn stop_edit_deadline(server: TestServer, channel_id: &str) -> TestServer {
    let (_, _, directory) = server.stop_keep_directory();
    let database = directory.path().join("server.sqlite3");
    {
        let connection = rusqlite::Connection::open(&database).expect("open database");
        connection
            .execute(
                "UPDATE channel_lifecycle
                 SET archived_at = '2026-01-01T00:00:00Z',
                     restore_deadline = '2026-01-02T00:00:00Z'
                 WHERE channel_id = ?1",
                rusqlite::params![channel_id],
            )
            .expect("move the deadline into the past");
    }
    let config = directory.path().join("server.toml");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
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

fn backup_restore(config: &Path, set: &Path, deletions: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "backup",
            "restore",
            "--config",
            config.to_str().expect("config path"),
            "--set",
            set.to_str().expect("set path"),
            "--deletions",
            deletions.to_str().expect("deletions path"),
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

fn count(database: &Path, sql: &str) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .query_row(sql, [], |row| row.get(0))
        .expect("count")
}

#[test]
fn purge_tombstone_reaches_the_backup_and_restore_reconciles_before_serving() {
    let issuer = TestIssuer::start();
    let (server, config) = start(&issuer);
    let admin = exchange(&server, &issuer);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    publish_status(&server, &token, &channel_id, 1, &session);

    // The pre-purge backup still contains the channel and its content.
    let pre_output_dir = private_tempdir();
    let pre_set = created_set(&backup_create(&config, pre_output_dir.path()));
    let pre_manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(pre_set.join("manifest.json")).expect("pre manifest"),
    )
    .expect("parse pre manifest");
    assert_eq!(
        pre_manifest["deletions_available"].as_bool(),
        Some(true),
        "a schema-12 set is authoritative even with zero tombstones"
    );
    assert_eq!(pre_manifest["deletions_count"].as_u64(), Some(0));

    // Archive, move the deadline into the past, and purge through F-041.
    let archived = archive_channel(&server, &token, &channel_id);
    assert_eq!(archived["state"].as_str(), Some("archived"));
    let server = stop_edit_deadline(server, &channel_id);
    let requested = purge(&server, &token, &channel_id);
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();
    wait_for_completed(&server, &token, &job_id);

    // A backup created after the purge carries the content-free tombstone.
    let post_output_dir = private_tempdir();
    let post_set = created_set(&backup_create(&config, post_output_dir.path()));
    let post_manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(post_set.join("manifest.json")).expect("post manifest"),
    )
    .expect("parse post manifest");
    assert_eq!(post_manifest["deletions_available"].as_bool(), Some(true));
    assert_eq!(post_manifest["deletions_count"].as_u64(), Some(1));
    let deletions_text =
        std::fs::read_to_string(post_set.join("deletions.jsonl")).expect("deletions log");
    let mut lines = deletions_text.lines();
    assert_eq!(lines.next(), Some("{\"version\":1}"));
    let record: Value = serde_json::from_str(lines.next().expect("one tombstone")).expect("record");
    assert_eq!(record["kind"].as_str(), Some("channel_purge"));
    assert_eq!(record["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(record["outcome"].as_str(), Some("removed"));
    for secret in [
        "pilot",
        "synthetic status",
        "synthetic content",
        "infra",
        "subject-a",
    ] {
        assert!(
            !deletions_text.contains(secret),
            "the deletion log carries no {secret}"
        );
    }

    // Restore the pre-purge set with the independent deletion log.
    let (replacement_dir, restored_config, restored_data) = replacement_host(&issuer);
    let restored = backup_restore(
        &restored_config,
        &pre_set,
        &post_set.join("deletions.jsonl"),
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    let report = envelope(&restored)["data"].clone();
    assert_eq!(report["deletions"].as_u64(), Some(1));
    assert_eq!(report["deletions_available"].as_bool(), Some(true));
    assert_eq!(report["deletions_pending"].as_u64(), Some(1));
    assert!(restored_data.join("pending-deletions.jsonl").is_file());

    // The restored server applies the record before it becomes ready.
    let restored_server = TestServer::start(&restored_config, replacement_dir);
    wait_until_ready(restored_server.address);
    assert_eq!(
        restored_server.readiness["deletions_applied"].as_u64(),
        Some(1),
        "readiness reports the applied deletion: {}",
        restored_server.readiness
    );
    assert_eq!(
        restored_server.readiness["deletions_unverified"].as_bool(),
        Some(false)
    );
    let database = restored_data.join("server.sqlite3");
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM channels WHERE channel_id = '{channel_id}'")
        ),
        0,
        "the purged channel row is gone before serving"
    );
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM messages WHERE channel_id = '{channel_id}'")
        ),
        0,
        "no message survives"
    );
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM events WHERE channel_id = '{channel_id}'")
        ),
        0,
        "no event survives"
    );
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM channel_memberships WHERE channel_id = '{channel_id}'")
        ),
        0,
        "no membership survives"
    );
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = '{channel_id}'")
        ),
        1,
        "the tombstone is the durable record"
    );
    assert!(
        !restored_data.join("pending-deletions.jsonl").exists(),
        "the pending log is renamed after application"
    );
    assert!(
        restored_data.join("deletions-applied.jsonl").is_file(),
        "the applied log is kept"
    );
    assert!(
        !restored_data.join("files").join(&channel_id).exists(),
        "the purged channel's files are gone"
    );

    // No deleted content is readable and the tombstone proves the purge.
    let (status, channels) = get(restored_server.address, "/v1/channels", Some(&token));
    assert_eq!(status, 200, "{channels}");
    assert!(
        !channels["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .any(|channel| channel["channel_id"].as_str() == Some(channel_id.as_str())),
        "the purged channel is not served: {channels}"
    );
    let (status, roster) = get(
        restored_server.address,
        &format!("/v1/channels/{channel_id}/roster"),
        Some(&token),
    );
    assert_eq!(
        status, 404,
        "the purged roster is the uniform 404: {roster}"
    );
    let (status, tombstone) = get(
        restored_server.address,
        &format!("/v1/channels/{channel_id}/tombstone"),
        Some(&token),
    );
    assert_eq!(status, 200, "{tombstone}");
    assert_eq!(tombstone["outcome"].as_str(), Some("removed"));

    // A reused display name receives a fresh channel ID and a fresh
    // membership. Nothing from the purged channel crosses the boundary.
    let reused = create_channel(&restored_server, &token, "pilot");
    let new_channel_id = reused["channel_id"]
        .as_str()
        .expect("new channel id")
        .to_owned();
    assert_ne!(new_channel_id, channel_id, "a reused name gets a new ID");
    assert!(reused["generation"].as_i64().unwrap_or(0) >= 1);
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM invitations WHERE channel_id = '{channel_id}'")
        ),
        0,
        "no old invitation survives"
    );
    assert_eq!(
        count(
            &database,
            &format!(
                "SELECT COUNT(*) FROM channel_memberships WHERE channel_id = '{new_channel_id}'"
            )
        ),
        1,
        "the new channel has its own membership"
    );
}

const SECOND_ORG: &str = "88888888-8888-4888-8888-888888888888";

fn exchange_as(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    organisation: &str,
) -> Value {
    let token = issuer.browser_token(subject, nonce);
    let (status, value) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "id_token": token,
            "flow": "browser",
            "nonce": nonce,
            "organisation_id": organisation,
            "device": {"hostname_label": "synthetic-deletions", "platform": "linux"},
        }),
        None,
    );
    assert_eq!(status, 200, "exchange {subject} failed: {value}");
    value
}

fn add_member(server: &TestServer, issuer: &TestIssuer, admin_token: &str, subject: &str) {
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "issuer": issuer.issuer(),
            "subject": subject,
        }),
        Some(admin_token),
    );
    assert_eq!(status, 201, "add member failed: {body}");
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

fn retirement_feed(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    after_revision: i64,
) -> (u16, Value) {
    get(
        server.address,
        &format!("/v1/channels/{channel_id}/retirements?after_revision={after_revision}"),
        Some(token),
    )
}

#[test]
fn the_retirement_feed_is_member_only_and_restore_reconciles_it_before_serving() {
    let issuer = TestIssuer::start();
    let (server, config) = start_with_orgs(
        &issuer,
        &[
            OrganisationSeed {
                id: ORG,
                name: "Synthetic",
                bootstrap_subject: "subject-a",
            },
            OrganisationSeed {
                id: SECOND_ORG,
                name: "Other",
                bootstrap_subject: "subject-c",
            },
        ],
    );
    let admin = exchange_as(&server, &issuer, "subject-a", "nonce-feed", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    publish_status(&server, &token, &channel_id, 1, &session);

    // A pre-trim backup still carries the message.
    let pre_output_dir = private_tempdir();
    let pre_set = created_set(&backup_create(&config, pre_output_dir.path()));
    let pre_manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(pre_set.join("manifest.json")).expect("pre manifest"),
    )
    .expect("parse pre manifest");
    assert_eq!(pre_manifest["deletions_count"].as_u64(), Some(0));

    // Trim through the real preview/apply routes.
    let (status, preview) = history_preview(&server, &token, &channel_id);
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["counts"]["threads"].as_i64(), Some(1));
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

    // The feed is content-free and ordered.
    let (status, feed) = retirement_feed(&server, &token, &channel_id, 0);
    assert_eq!(status, 200, "{feed}");
    assert_eq!(feed["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(feed["retention_revision"].as_i64(), Some(1));
    assert_eq!(feed["has_more"].as_bool(), Some(false));
    let records = feed["records"].as_array().expect("records");
    assert_eq!(records.len(), 1, "{feed}");
    assert_eq!(feed["next_after_revision"].as_i64(), Some(1));
    assert_eq!(feed["next_after_message_id"], Value::Null);
    assert_eq!(feed["complete_through_revision"].as_i64(), Some(1));
    for key in ["body", "subject", "name", "sender", "recipient"] {
        assert!(records[0].get(key).is_none(), "the feed carries no {key}");
    }
    assert!(!feed.to_string().contains("synthetic status"), "no content");
    let (status, empty) = retirement_feed(&server, &token, &channel_id, 1);
    assert_eq!(status, 200, "{empty}");
    assert_eq!(empty["records"].as_array().unwrap().len(), 0);
    assert_eq!(empty["has_more"].as_bool(), Some(false));

    // A member of the organisation who is not a channel member, and another
    // organisation's administrator, both get the uniform 404.
    add_member(&server, &issuer, &token, "subject-b");
    let outsider = exchange_as(&server, &issuer, "subject-b", "nonce-outsider", ORG);
    let (status, body) = retirement_feed(&server, &access(&outsider), &channel_id, 0);
    assert_eq!(status, 404, "a non-member is the uniform 404: {body}");
    let foreign = exchange_as(&server, &issuer, "subject-c", "nonce-foreign", SECOND_ORG);
    let (status, body) = retirement_feed(&server, &access(&foreign), &channel_id, 0);
    assert_eq!(
        status, 404,
        "another organisation is the uniform 404: {body}"
    );

    // A post-trim backup carries the content-free retirement record.
    let post_output_dir = private_tempdir();
    let post_set = created_set(&backup_create(&config, post_output_dir.path()));
    let post_manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(post_set.join("manifest.json")).expect("post manifest"),
    )
    .expect("parse post manifest");
    assert_eq!(post_manifest["deletions_count"].as_u64(), Some(1));
    let deletions_text =
        std::fs::read_to_string(post_set.join("deletions.jsonl")).expect("deletions log");
    assert!(
        deletions_text.contains("\"message_retired\""),
        "{deletions_text}"
    );
    assert!(
        !deletions_text.contains("synthetic status"),
        "no body content"
    );

    // Restore the pre-trim set with the post-trim log. The restored server
    // applies the retirement before readiness and serves no retired content.
    let (replacement_dir, restored_config, restored_data) = replacement_host(&issuer);
    let restored = backup_restore(
        &restored_config,
        &pre_set,
        &post_set.join("deletions.jsonl"),
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    let report = envelope(&restored)["data"].clone();
    assert_eq!(report["deletions"].as_u64(), Some(1));
    assert_eq!(report["deletions_pending"].as_u64(), Some(1));
    let restored_server = TestServer::start(&restored_config, replacement_dir);
    wait_until_ready(restored_server.address);
    assert_eq!(
        restored_server.readiness["deletions_applied"].as_u64(),
        Some(1),
        "readiness reports the applied retirement: {}",
        restored_server.readiness
    );
    let database = restored_data.join("server.sqlite3");
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM messages WHERE channel_id = '{channel_id}'")
        ),
        0,
        "no retired message survives the restore"
    );
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM message_retirements WHERE channel_id = '{channel_id}'")
        ),
        1,
        "the retirement record is the durable proof"
    );
    assert_eq!(
        count(
            &database,
            &format!("SELECT COUNT(*) FROM trim_jobs WHERE channel_id = '{channel_id}'")
        ),
        0,
        "the synthetic restore job leaves no trace"
    );
    let revision: i64 = {
        let connection = rusqlite::Connection::open(&database).expect("open restored database");
        connection
            .query_row(
                "SELECT revision FROM channel_retention WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("revision")
    };
    assert_eq!(
        revision, 1,
        "the restored server's revision follows the record"
    );
}
