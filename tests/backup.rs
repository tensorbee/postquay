//! F-032 backup and restore integration tests.
//!
//! The real `postquay backup create|restore` binary, a real `postquay serve`
//! and synthetic accounts only. The restore drill is local and simulated on a
//! fresh temporary data directory; it never provisions or contacts a paid host
//! (S5-O1). The optional encryption test uses a synthetic `age` stand-in on
//! PATH; no key material exists anywhere.

mod support;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use support::server::{
    OrganisationSeed, TestServer, config_text, delete, get, invite, patch, post, private_tempdir,
    read_json, wait_until_ready,
};

const ORG: &str = "66666666-6666-4666-8666-666666666666";
const CHUNK: usize = 1024 * 1024;
const SUBJECT: &str = "Can you deploy?";
const BODY: &str = "Synthetic body for the restore drill.";

fn start() -> (TestServer, PathBuf) {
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
    (server, config)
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

fn device(value: &Value) -> String {
    value["device"]["device_id"]
        .as_str()
        .expect("device id")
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

fn reserve(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/uploads"),
        body,
        Some(token),
    )
}

fn patch_chunk(
    address: std::net::SocketAddr,
    token: &str,
    upload_id: &str,
    offset: u64,
    bytes: &[u8],
) -> (u16, Value) {
    let url = format!("http://{address}/v1/uploads/{upload_id}?offset={offset}");
    match ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
        .patch(&url)
        .set("authorization", &format!("Bearer {token}"))
        .set("content-type", "application/octet-stream")
        .send_bytes(bytes)
    {
        Ok(response) => (response.status(), read_json(response)),
        Err(ureq::Error::Status(status, response)) => (status, read_json(response)),
        Err(error) => panic!("chunk failed: {error}"),
    }
}

fn publish(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        body,
        Some(token),
    )
}

fn download(
    address: std::net::SocketAddr,
    token: &str,
    channel_id: &str,
    message_id: &str,
    index: i64,
) -> (u16, Vec<u8>) {
    let url = format!(
        "http://{address}/v1/channels/{channel_id}/messages/{message_id}/attachments/{index}"
    );
    match ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
        .get(&url)
        .set("authorization", &format!("Bearer {token}"))
        .call()
    {
        Ok(response) => {
            let status = response.status();
            let mut bytes = Vec::new();
            response
                .into_reader()
                .read_to_end(&mut bytes)
                .expect("read the blob");
            (status, bytes)
        }
        Err(ureq::Error::Status(status, response)) => {
            let mut bytes = Vec::new();
            let _ = response.into_reader().read_to_end(&mut bytes);
            (status, bytes)
        }
        Err(error) => panic!("download failed: {error}"),
    }
}

fn attachment_bytes() -> Vec<u8> {
    (0..3_000u32)
        .map(|index| (index.wrapping_mul(37) ^ (index >> 3)) as u8)
        .collect()
}

fn sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn sha256_file(path: &Path) -> String {
    sha256(&std::fs::read(path).expect("read file"))
}

fn postquay(args: &[&str], path_env: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = path_env {
        command.env("PATH", path);
    }
    command.output().expect("run the postquay binary")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

/// A synthetic server with one published message and attachment, a revoked
/// device, a disabled membership and an interrupted upload.
struct Pilot {
    server: TestServer,
    config: PathBuf,
    channel_id: String,
    message_id: String,
    session_id: String,
    admin_token: String,
    revoked_token: String,
    disabled_token: String,
    bytes: Vec<u8>,
}

fn pilot() -> Pilot {
    let (server, config) = start();

    let admin = exchange(&server, "subject-a", "host-a");
    let admin_token = access(&admin);

    let member = add_member(&server, &admin_token, "subject-b");
    assert_eq!(member["role"].as_str(), Some("member"));
    let revoked = exchange(&server, "subject-b", "host-b");
    let revoked_token = access(&revoked);

    add_member(&server, &admin_token, "subject-c");
    let disabled = exchange(&server, "subject-c", "host-c");
    let disabled_token = access(&disabled);

    let channel = create_channel(&server, &admin_token);
    let channel_id = channel["channel_id"].as_str().expect("channel").to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &agent_id);
    let session_id = session["session_id"].as_str().expect("session").to_owned();

    // Publish one message with one attachment.
    let bytes = attachment_bytes();
    let digest = sha256(&bytes);
    let message_id = uuid::Uuid::new_v4().to_string();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let reservation = json!({
        "operation_id": operation_id,
        "message_id": message_id,
        "generation": 1,
        "session_id": session_id,
        "manifest_index": 1,
        "name": "evidence.bin",
        "size_bytes": bytes.len() as u64,
        "sha256": digest,
    });
    let (status, reserved) = reserve(&server, &admin_token, &channel_id, &reservation);
    assert_eq!(status, 201, "{reserved}");
    let upload_id = reserved["upload_id"].as_str().expect("upload").to_owned();
    let (status, body) = patch_chunk(server.address, &admin_token, &upload_id, 0, &bytes);
    assert_eq!(status, 200, "{body}");
    let (status, completed) = post(
        server.address,
        &format!("/v1/uploads/{upload_id}/complete"),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{completed}");
    let publish_body = json!({
        "message_id": message_id,
        "operation_id": operation_id,
        "generation": 1,
        "session_id": session_id,
        "kind": "question",
        "subject": SUBJECT,
        "body": BODY,
        "attachments": [{
            "upload_id": upload_id,
            "manifest_index": 1,
            "name": "evidence.bin",
            "size_bytes": bytes.len() as u64,
            "sha256": digest,
        }],
    });
    let (status, published) = publish(&server, &admin_token, &channel_id, &publish_body);
    assert_eq!(status, 201, "{published}");

    // An interrupted upload: reserved and partly staged, never completed.
    let interrupted_message = uuid::Uuid::new_v4().to_string();
    let interrupted = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "message_id": interrupted_message,
        "generation": 1,
        "session_id": session_id,
        "manifest_index": 1,
        "name": "partial.bin",
        "size_bytes": (CHUNK + 512) as u64,
        "sha256": "b".repeat(64),
    });
    let (status, reserved) = reserve(&server, &admin_token, &channel_id, &interrupted);
    assert_eq!(status, 201, "{reserved}");
    let interrupted_upload = reserved["upload_id"].as_str().expect("upload").to_owned();
    let (status, body) = patch_chunk(
        server.address,
        &admin_token,
        &interrupted_upload,
        0,
        &vec![7u8; 4096],
    );
    assert_eq!(status, 200, "{body}");

    // Revoke one device and disable another account's membership.
    let (status, body) = post(
        server.address,
        &format!("/v1/admin/devices/{}/revoke", device(&revoked)),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 204, "{body}");
    let (status, body) = patch(
        server.address,
        &format!("/v1/admin/members/{}", account(&disabled)),
        &json!({"state": "disabled"}),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{body}");

    Pilot {
        server,
        config,
        channel_id,
        message_id,
        session_id,
        admin_token,
        revoked_token,
        disabled_token,
        bytes,
    }
}

/// A fresh data directory and configuration, standing in for a replacement
/// host. The directory itself is created by the restore.
fn replacement_host() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let directory = private_tempdir();
    let data_dir = directory.path().join("server-data");
    let config = directory.path().join("server.toml");
    let seeds = [OrganisationSeed {
        id: ORG,
        name: "Synthetic",
        admin: "subject-a",
    }];
    std::fs::write(&config, config_text(&data_dir, "127.0.0.1:0", &seeds)).expect("write config");
    (directory, config, data_dir)
}

fn backup_create(config: &Path, output: &Path, extra: &[&str]) -> Output {
    let config = config.display().to_string();
    let output = output.display().to_string();
    let mut args = vec![
        "backup",
        "create",
        "--config",
        config.as_str(),
        "--output",
        output.as_str(),
    ];
    args.extend_from_slice(extra);
    args.push("--json");
    postquay(&args, None)
}

fn backup_restore(config: &Path, set: &Path, extra: &[&str]) -> Output {
    let config = config.display().to_string();
    let set = set.display().to_string();
    let mut args = vec![
        "backup",
        "restore",
        "--config",
        config.as_str(),
        "--set",
        set.as_str(),
    ];
    args.extend_from_slice(extra);
    args.push("--json");
    postquay(&args, None)
}

fn backup_deletions(config: &Path, out: &Path) -> Output {
    let config = config.display().to_string();
    let out = out.display().to_string();
    postquay(
        &[
            "backup",
            "deletions",
            "--config",
            config.as_str(),
            "--out",
            out.as_str(),
            "--json",
        ],
        None,
    )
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

fn restored_report(output: &Output) -> Value {
    let envelope = envelope(output);
    assert_eq!(envelope["ok"].as_bool(), Some(true), "{envelope}");
    envelope["data"].clone()
}

fn row_count(database: &Path, sql: &str) -> i64 {
    let connection = support::server::open_db(database);
    connection
        .query_row(sql, [], |row| row.get(0))
        .expect("query the restored database")
}

#[test]
fn restore_an_interrupted_pilot_on_a_fresh_host() {
    let pilot = pilot();
    let live_database = pilot.server.database();
    let live_digest = sha256_file(&live_database);
    let live_entries: Vec<_> = std::fs::read_dir(pilot.server.directory.as_ref().unwrap().path())
        .expect("live data directory")
        .map(|entry| entry.expect("entry").file_name())
        .collect();

    // Back up while the server is running.
    let output_dir = private_tempdir();
    let created = backup_create(&pilot.config, output_dir.path(), &[]);
    assert_eq!(
        created.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&created.stdout)
    );
    let set = created_set(&created);
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(set.join("manifest.json")).unwrap())
            .expect("manifest");
    assert_eq!(manifest["format_version"].as_i64(), Some(1));
    assert_eq!(manifest["complete"].as_bool(), Some(true));
    assert_eq!(manifest["schema_version"].as_i64(), Some(52));
    assert_eq!(manifest["application_version"].as_str(), Some("0.1.0"));
    assert_eq!(manifest["encryption"].as_str(), Some("none"));
    assert_eq!(manifest["deletions_available"].as_bool(), Some(true));
    assert_eq!(manifest["counts"]["channels"].as_i64(), Some(1));
    assert_eq!(manifest["counts"]["messages"].as_i64(), Some(1));
    assert_eq!(manifest["counts"]["attachments"].as_i64(), Some(1));
    assert_eq!(manifest["counts"]["blobs"].as_i64(), Some(1));
    let blobs = manifest["blobs"].as_array().expect("blobs");
    assert_eq!(blobs.len(), 1);
    assert_eq!(
        blobs[0]["channel_id"].as_str(),
        Some(pilot.channel_id.as_str())
    );
    assert_eq!(
        blobs[0]["size_bytes"].as_u64(),
        Some(pilot.bytes.len() as u64)
    );
    assert_eq!(
        blobs[0]["sha256"].as_str(),
        Some(sha256(&pilot.bytes).as_str())
    );

    // No bodies, subjects or portable names in the manifest or the envelope.
    let manifest_text = std::fs::read_to_string(set.join("manifest.json")).unwrap();
    for secret in [
        BODY,
        SUBJECT,
        "evidence.bin",
        "partial.bin",
        "infra",
        "host-a",
    ] {
        assert!(
            !manifest_text.contains(secret),
            "the manifest has no {secret}"
        );
    }
    assert!(!String::from_utf8_lossy(&created.stdout).contains(BODY));
    assert!(set.join("files").join(&pilot.channel_id).is_dir());
    assert!(set.join("revocations.jsonl").is_file());
    assert!(set.join("audit.jsonl").is_file());
    assert_eq!(
        std::fs::read_to_string(set.join("deletions.jsonl")).unwrap(),
        "{\"version\":1}\n"
    );
    assert!(set.join("checksums.sha256").is_file());

    // The live database was read, never written: no journal appears and the
    // database file is unchanged.
    assert_eq!(sha256_file(&live_database), live_digest);
    assert!(
        !pilot
            .server
            .directory
            .as_ref()
            .unwrap()
            .path()
            .join("server.sqlite3-journal")
            .exists()
    );
    let after_entries: Vec<_> = std::fs::read_dir(pilot.server.directory.as_ref().unwrap().path())
        .expect("live data directory")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(live_entries.len(), after_entries.len());

    // Restore into a fresh data directory (a simulated replacement host) with
    // the separately replicated deletion log the runbook requires.
    let (_replacement_dir, restored_config, restored_data) = replacement_host();
    let log_dir = private_tempdir();
    let independent = log_dir.path().join("deletions.jsonl");
    let exported = backup_deletions(&pilot.config, &independent);
    // A bare file name means the folder one is in.
    let here = tempfile::tempdir().expect("folder");
    let bare = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["backup", "deletions", "--config"])
        .arg(&pilot.config)
        .args(["--out", "log.jsonl", "--json"])
        .current_dir(here.path())
        .output()
        .expect("run the postquay binary");
    assert_eq!(envelope(&bare)["ok"].as_bool(), Some(true));
    assert!(here.path().join("log.jsonl").is_file());
    assert_eq!(
        exported.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&exported.stdout)
    );
    let restored = backup_restore(
        &restored_config,
        &set,
        &["--deletions", independent.to_str().expect("path")],
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    let report = restored_report(&restored);
    assert_eq!(report["schema_version"].as_i64(), Some(52));
    assert_eq!(report["application_version"].as_str(), Some("0.1.0"));
    assert_eq!(report["revocations"].as_u64(), Some(2));
    assert_eq!(report["deletions"].as_u64(), Some(0));
    assert_eq!(report["deletions_available"].as_bool(), Some(true));
    assert_eq!(report["deletions_independent"].as_bool(), Some(true));
    assert!(report["recovery_ms"].as_u64().is_some());
    let heads = report["channel_heads"]
        .as_array()
        .expect("the restore report carries the restored per-channel heads");
    assert_eq!(
        heads.len() as i64,
        report["counts"]["channels"].as_i64().expect("channels")
    );
    assert!(
        heads.iter().any(|head| {
            head["channel_id"].as_str() == Some(pilot.channel_id.as_str())
                && head["head_seq"].as_u64().is_some()
                && head.get("name").is_none()
        }),
        "the restored head for the pilot channel is present as IDs only: {heads:?}"
    );
    assert_eq!(
        PathBuf::from(report["restored_to"].as_str().expect("restored_to")),
        restored_data
    );

    assert!(!restored_data.join("server.lock").exists());
    assert!(!restored_data.join("server.sqlite3-wal").exists());

    // Start the restored server on the fresh directory.
    let restored_server = TestServer::start(&restored_config, _replacement_dir);
    wait_until_ready(restored_server.address);
    let restored_database = restored_data.join("server.sqlite3");

    // The message and attachment bytes are intact.
    let (status, channels) = get(
        restored_server.address,
        "/v1/channels",
        Some(&pilot.admin_token),
    );
    assert_eq!(status, 200, "{channels}");
    assert!(
        channels["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .any(|channel| channel["channel_id"].as_str() == Some(pilot.channel_id.as_str())),
        "{channels}"
    );
    let (status, events) = get(
        restored_server.address,
        &format!("/v1/channels/{}/events", pilot.channel_id),
        Some(&pilot.admin_token),
    );
    assert_eq!(status, 200, "{events}");
    let events_text = events.to_string();
    assert!(events_text.contains(BODY), "{events_text}");
    assert!(events_text.contains(SUBJECT), "{events_text}");
    let (status, bytes) = download(
        restored_server.address,
        &pilot.admin_token,
        &pilot.channel_id,
        &pilot.message_id,
        1,
    );
    assert_eq!(status, 200);
    assert_eq!(bytes, pilot.bytes);
    assert_eq!(sha256(&bytes), sha256(&pilot.bytes));

    // Revoked device and disabled membership are refused.
    let (status, body) = get(
        restored_server.address,
        "/v1/session",
        Some(&pilot.revoked_token),
    );
    assert_eq!(status, 401, "{body}");
    let (status, body) = get(
        restored_server.address,
        "/v1/session",
        Some(&pilot.disabled_token),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("account_disabled"));
    assert_eq!(
        row_count(
            &restored_database,
            "SELECT count(*) FROM device_org_grants WHERE state = 'revoked'"
        ),
        1
    );
    assert_eq!(
        row_count(
            &restored_database,
            "SELECT count(*) FROM org_memberships WHERE state = 'disabled'"
        ),
        1
    );

    // Sessions are ended and the interrupted upload is expired with no stage.
    assert_eq!(
        row_count(
            &restored_database,
            "SELECT count(*) FROM agent_sessions WHERE ended_at IS NULL"
        ),
        0
    );
    assert_eq!(
        row_count(
            &restored_database,
            "SELECT count(*) FROM uploads WHERE state IN ('reserved','uploading')"
        ),
        0
    );
    let stage = restored_data.join("stage");
    assert_eq!(
        std::fs::read_dir(&stage).expect("stage directory").count(),
        0,
        "no stage file is restored"
    );
    assert!(restored_data.join("maintenance").is_dir());

    // The source server keeps running and serving.
    let (status, _) = get(pilot.server.address, "/livez", None);
    assert_eq!(status, 200);
    let (status, _) = get(
        pilot.server.address,
        "/v1/channels",
        Some(&pilot.admin_token),
    );
    assert_eq!(status, 200);

    // The restored set is not left behind in the live data directory.
    assert_eq!(
        row_count(&restored_database, "SELECT count(*) FROM channels"),
        1
    );
    drop(restored_server);
}

#[test]
fn restore_refuses_a_corrupt_or_incomplete_set_and_a_non_empty_target() {
    let pilot = pilot();
    let output_dir = private_tempdir();
    let set = created_set(&backup_create(&pilot.config, output_dir.path(), &[]));
    let (_replacement_dir, restored_config, restored_data) = replacement_host();

    // A non-empty target is refused and left untouched while the set is intact.
    std::fs::create_dir(&restored_data).expect("target");
    std::fs::write(restored_data.join("keep.txt"), b"keep").expect("keep file");
    let refused = backup_restore(&restored_config, &set, &[]);
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        envelope(&refused)["error"]["code"].as_str(),
        Some("backup_target_not_empty")
    );
    assert_eq!(
        std::fs::read(restored_data.join("keep.txt")).expect("keep file"),
        b"keep"
    );
    std::fs::remove_dir_all(&restored_data).expect("remove non-empty target");

    // Corrupt one blob.
    let blob_path = std::fs::read_dir(set.join("files").join(&pilot.channel_id))
        .expect("blob directory")
        .next()
        .expect("one blob")
        .expect("entry")
        .path();
    let mut blob = std::fs::read(&blob_path).expect("read blob");
    let last = blob.len() - 1;
    blob[last] ^= 0xff;
    std::fs::write(&blob_path, &blob).expect("corrupt blob");
    let refused = backup_restore(&restored_config, &set, &[]);
    assert_eq!(
        refused.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let refused_envelope = envelope(&refused);
    assert_eq!(refused_envelope["ok"].as_bool(), Some(false));
    assert_eq!(
        refused_envelope["error"]["code"].as_str(),
        Some("backup_set_corrupt")
    );
    assert!(
        !restored_data.exists(),
        "a failed restore creates no target"
    );

    // A set without a manifest is incomplete.
    std::fs::remove_file(set.join("manifest.json")).expect("remove manifest");
    let refused = backup_restore(&restored_config, &set, &[]);
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        envelope(&refused)["error"]["code"].as_str(),
        Some("backup_set_incomplete")
    );
    assert!(!restored_data.exists());
    let _ = delete(pilot.server.address, "/v1/session", Some(&pilot.session_id));
}

#[test]
fn an_older_schema_set_is_migrated_forward_by_serve() {
    let pilot = pilot();
    let output_dir = private_tempdir();
    let set = created_set(&backup_create(&pilot.config, output_dir.path(), &[]));

    // Rewrite the set as a schema-6 set: drop the schema-7 objects, remove the
    // blob files, update the manifest and the checksums.
    let database = set.join("server.sqlite3");
    {
        let connection = support::server::open_db(&database);
        connection
            .execute_batch(
                "DROP TRIGGER remove_retired_task_broker_notices;
                 DROP TABLE fleet_broker_steps;
                 DROP TABLE fleet_broker_requests;
                 DROP TABLE fleet_coordinator_actions;
                 DROP TABLE fleet_coordinator_requests;
                 DROP TABLE github_bridge_deliveries;
                 DROP TABLE github_bridge_poll;
                 DROP TABLE fleet_operator_send_receipts;
                 DROP TABLE fleet_action_deliveries;
                 DROP TABLE fleet_action_decisions;
                 DROP TABLE fleet_action_requests;
                 DROP TRIGGER fleet_audit_catalog_delete;
                 DROP TRIGGER fleet_audit_message_index;
                 DROP TRIGGER fleet_audit_message_delete;
                 DROP TRIGGER fleet_audit_decision_index;
                 DROP TRIGGER fleet_audit_decision_delete;
                 DROP TRIGGER fleet_audit_handoff_index;
                 DROP TRIGGER fleet_audit_handoff_delete;
                 DROP TRIGGER fleet_audit_lease_index;
                 DROP TRIGGER fleet_audit_lease_delete;
                 DROP TRIGGER fleet_audit_topic_index;
                 DROP TRIGGER fleet_audit_topic_delete;
                 DROP TRIGGER fleet_audit_retirement_delete;
                 DROP TABLE fleet_audit_text;
                 DROP TABLE fleet_audit_catalog;
                 DROP TRIGGER fleet_touched_paths_clear;
                 DROP TABLE fleet_touched_paths;
                 DROP TABLE fleet_sequence_receipts;
                 DROP TABLE fleet_sequence_pools;
                 DROP TABLE fleet_lock_releases;
                 DROP TABLE fleet_handoffs;
                 DROP TABLE fleet_checklist_receipts;
                 DROP TABLE fleet_checklist_items;
                 DROP TABLE pinned_decisions;
                 DROP TABLE project_content_policies;
                 DROP TABLE organisation_content_policies;
                 DROP TABLE fleet_approval_observations;
                 DROP TABLE fleet_topic_deliveries;
                 DROP TABLE fleet_topic_messages;
                 DROP TABLE fleet_topic_subscriptions;
                 DROP TABLE fleet_topics;
                 DROP TABLE fleet_lock_reclaims;
                 DROP TABLE fleet_locks;
                 DROP TABLE fleet_coordinator_alerts;
                 DROP TABLE fleet_deputies;
                 DROP TABLE fleet_coordinators;
                 DROP TABLE fleet_handovers;
                 DROP TRIGGER delete_implicit_project_with_channel;
                 DROP TRIGGER channel_project_same_org;
                 DROP TRIGGER project_from_legacy_channel;
                 DROP INDEX channels_by_project;
                 ALTER TABLE channels DROP COLUMN project_id;
                 DROP TABLE role_leases;
                 DROP TABLE project_roles;
                 DROP TABLE project_repositories;
                 DROP TABLE project_memberships;
                 DROP TABLE projects;
                 DROP TABLE review_receipts;
                 DROP TABLE review_events;
                 DROP TABLE review_findings;
                 DROP TABLE review_passes;
                 DROP TABLE review_threads;
                 DROP TABLE shared_task_cleanup_receipts;
                 DROP TABLE shared_task_retirements;
                 DROP TABLE shared_task_receipts;
                 DROP TABLE shared_task_events;
                 DROP TABLE shared_tasks;
                 DROP INDEX channel_agent_names_by_agent;
                 DROP INDEX channel_memberships_active_by_account;
                 DROP INDEX agent_sessions_open_by_account;
                 DROP INDEX agent_sessions_open_by_device;
                 DROP INDEX device_org_grants_by_device;
                 DROP INDEX events_agent_ops;
                 DROP INDEX channel_agents_by_channel;
                 DROP INDEX events_work_transferred;
                 DROP INDEX access_tokens_by_expiry;
                 DROP INDEX refresh_used_by_expiry;
                 DROP INDEX message_receipts_by_operation;
                 DROP INDEX events_by_thread;
                 DROP TABLE passwords;
                 DROP TABLE approvals;
                 DROP TABLE web_links;
                 DROP TABLE web_sessions;
                 DROP TABLE passkey_challenges;
                 DROP TABLE passkeys;
                 DROP TABLE invites;
                 DROP TABLE server_settings;
                 ALTER TABLE refresh_credentials DROP COLUMN key_id;
                 DROP TABLE script_keys;
                 DELETE FROM org_audit WHERE actor_account_id IS NULL;
                 CREATE TABLE exchanged_id_tokens (
                     token_hash BLOB PRIMARY KEY CHECK(length(token_hash) = 32),
                     expires_at TEXT NOT NULL
                 ) STRICT;
                 DROP TRIGGER events_immutable_delete;
                 CREATE TRIGGER events_immutable_delete
                 BEFORE DELETE ON events
                 BEGIN
                     SELECT RAISE(ABORT, 'events are immutable');
                 END;
                 DROP TRIGGER messages_immutable_delete;
                 CREATE TRIGGER messages_immutable_delete
                 BEFORE DELETE ON messages
                 BEGIN
                     SELECT RAISE(ABORT, 'messages are immutable');
                 END;
                 DROP TABLE purge_inventory;
                 DROP TABLE purge_approvals;
                 DROP TABLE purge_jobs;
                 DROP TABLE channel_tombstones;
                 DROP TABLE message_attachments;
                 DROP TABLE uploads;
                 DROP TABLE blobs;
                 DROP TABLE override_audit;
                 DROP TABLE proposal_approvals;
                 DROP TABLE proposal_items;
                 DROP TABLE transfer_proposals;
                 DROP TABLE transition_previews;
                 DROP TABLE named_duties;
                 DROP TABLE lifecycle_audit;
                 DROP TABLE lifecycle_tickets;
                 DROP TABLE channel_lifecycle;
                 DROP TABLE notice_receipts;
                 DROP TABLE coordinator_leases;
                 DROP TABLE channel_coordinators;
                 DROP TABLE mutation_receipts;
                 DROP TABLE claim_effects;
                 DROP TABLE claim_fencing_counters;
                 DROP TABLE claims;
                 DROP TABLE work_assignments;
                 DROP TABLE retention_audit;
                 DROP TABLE retention_policies;
                 DROP TABLE retention_previews;
                 DROP TRIGGER channels_retention_row;
                 DROP TABLE channel_retention;
                 DROP INDEX messages_by_thread;
                 DROP TABLE trim_items;
                 DROP TABLE trim_jobs;
                 DROP TABLE message_retirements;
                 ALTER TABLE refresh_credentials DROP COLUMN authenticated_at;
                 PRAGMA user_version = 6;",
            )
            .expect("rewrite the set as schema 6");
    }
    std::fs::remove_dir_all(set.join("files")).expect("remove blob files");
    let mut manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(set.join("manifest.json")).expect("manifest"),
    )
    .expect("manifest");
    manifest["schema_version"] = json!(6);
    manifest["deletions_available"] = json!(false);
    manifest["counts"]["attachments"] = json!(0);
    manifest["counts"]["blobs"] = json!(0);
    manifest["blobs"] = json!([]);
    manifest["sqlite_sha256"] = json!(sha256_file(&database));
    std::fs::write(
        set.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).expect("manifest json"),
    )
    .expect("write manifest");
    let mut checksums = String::new();
    for name in [
        "server.sqlite3",
        "revocations.jsonl",
        "audit.jsonl",
        "deletions.jsonl",
    ] {
        checksums.push_str(&format!("{}  {name}\n", sha256_file(&set.join(name))));
    }
    std::fs::write(set.join("checksums.sha256"), checksums).expect("write checksums");

    let (_replacement_dir, restored_config, restored_data) = replacement_host();
    // A set that predates the tombstone export carries no authoritative log, so
    // the operator supplies a version-only independent log.
    let log_dir = private_tempdir();
    let independent = log_dir.path().join("deletions.jsonl");
    std::fs::write(&independent, "{\"version\":1}\n").expect("version-only log");
    let restored = backup_restore(
        &restored_config,
        &set,
        &["--deletions", independent.to_str().expect("path")],
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    let report = restored_report(&restored);
    assert_eq!(report["schema_version"].as_i64(), Some(6));
    assert_eq!(report["deletions_independent"].as_bool(), Some(true));

    // `serve` migrates the older set forward on start.
    let restored_server = TestServer::start(&restored_config, _replacement_dir);
    wait_until_ready(restored_server.address);
    let restored_database = restored_data.join("server.sqlite3");
    assert_eq!(
        row_count(&restored_database, "PRAGMA user_version"),
        52,
        "serve migrates the restored set forward"
    );
    assert_eq!(
        row_count(
            &restored_database,
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'uploads'"
        ),
        1
    );
    let message_count = row_count(&restored_database, "SELECT count(*) FROM messages");
    assert!(message_count > 0);
    assert_eq!(
        row_count(
            &restored_database,
            "SELECT count(*) FROM fleet_audit_catalog WHERE kind = 'message'"
        ),
        message_count
    );
    // Schema 016 ends every earlier credential, so the person connects again
    // and keeps the same account and channels.
    let (status, refused) = get(
        restored_server.address,
        "/v1/channels",
        Some(&pilot.admin_token),
    );
    assert_eq!(status, 401, "{refused}");
    let admin_token = access(&exchange(&restored_server, "subject-a", "admin-host"));
    let (status, channels) = get(restored_server.address, "/v1/channels", Some(&admin_token));
    assert_eq!(status, 200, "{channels}");
    let (status, bytes) = download(
        restored_server.address,
        &admin_token,
        &pilot.channel_id,
        &pilot.message_id,
        1,
    );
    // The schema-6 set carries no blob, so the attachment reference is gone.
    assert_eq!(status, 404, "{bytes:?}");
}

#[test]
fn the_default_set_is_plaintext_and_a_requested_encryptor_fails_closed() {
    let pilot = pilot();
    let output_dir = private_tempdir();

    // With no external tool on PATH, a requested encryption fails closed with
    // exit 4 before any set is written.
    let empty = private_tempdir();
    let config = pilot.config.display().to_string();
    let output = output_dir.path().display().to_string();
    let refused = postquay(
        &[
            "backup",
            "create",
            "--config",
            config.as_str(),
            "--output",
            output.as_str(),
            "--encrypt-to",
            "age1synthetic",
            "--json",
        ],
        Some(empty.path().to_str().expect("empty PATH")),
    );
    assert_eq!(
        refused.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&refused.stdout)
    );
    assert_eq!(
        envelope(&refused)["error"]["code"].as_str(),
        Some("encryptor_unavailable")
    );
    assert_eq!(
        std::fs::read_dir(output_dir.path())
            .expect("output directory")
            .count(),
        0,
        "no plaintext set is left behind"
    );

    // The default path is plaintext and restores without a key.
    let set = created_set(&backup_create(&pilot.config, output_dir.path(), &[]));
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(set.join("manifest.json")).unwrap())
            .expect("manifest");
    assert_eq!(manifest["encryption"].as_str(), Some("none"));
    assert!(set.join("server.sqlite3").is_file());
    let (_replacement_dir, restored_config, restored_data) = replacement_host();
    let overridden = backup_restore(&restored_config, &set, &["--no-independent-deletions"]);
    assert_eq!(
        overridden.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&overridden.stdout)
    );
    assert_eq!(
        restored_report(&overridden)["deletions_independent"].as_bool(),
        Some(false)
    );
    assert!(restored_data.join("server.sqlite3").is_file());

    let _ = delete(pilot.server.address, "/v1/session", Some(&pilot.session_id));
}

#[cfg(unix)]
#[test]
fn an_encrypted_set_round_trips_through_an_external_tool() {
    const FAKE_AGE: &str = r#"#!/bin/sh
set -eu
mode=encrypt
out=""
input=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --version) echo fake-age-1; exit 0 ;;
    --encrypt) mode=encrypt; shift ;;
    --decrypt) mode=decrypt; shift ;;
    --output) out="$2"; shift 2 ;;
    --recipient) shift 2 ;;
    --identity) [ -f "$2" ] || exit 1; shift 2 ;;
    *) input="$1"; shift ;;
  esac
done
if [ "$mode" = "decrypt" ]; then
  tail -c +8 "$input" > "$out"
else
  { printf 'FAKEAGE'; cat "$input"; } > "$out"
fi
"#;

    let tool = private_tempdir();
    let tool_path = format!(
        "{}:{}",
        tool.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let program = tool.path().join("age");
    std::fs::write(&program, FAKE_AGE).expect("write the synthetic tool");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("make the tool executable");
    }

    let pilot = pilot();
    let output_dir = private_tempdir();
    let config = pilot.config.display().to_string();
    let output = output_dir.path().display().to_string();
    let created = postquay(
        &[
            "backup",
            "create",
            "--config",
            config.as_str(),
            "--output",
            output.as_str(),
            "--encrypt-to",
            "age1synthetic",
            "--json",
        ],
        Some(&tool_path),
    );
    assert_eq!(
        created.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&created.stdout)
    );
    let set = created_set(&created);
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(set.join("manifest.json")).unwrap())
            .expect("manifest");
    assert_eq!(manifest["encryption"].as_str(), Some("age1synthetic"));
    assert!(set.join("server.sqlite3.age").is_file());
    assert!(!set.join("server.sqlite3").exists());
    let stored = std::fs::read(set.join("server.sqlite3.age")).expect("ciphertext");
    assert_eq!(&stored[..7], b"FAKEAGE", "the set is not plaintext");

    let (_replacement_dir, restored_config, restored_data) = replacement_host();
    let config = restored_config.display().to_string();
    let set_path = set.display().to_string();
    let without_identity = postquay(
        &[
            "backup",
            "restore",
            "--config",
            config.as_str(),
            "--set",
            set_path.as_str(),
            "--json",
        ],
        Some(&tool_path),
    );
    assert_eq!(without_identity.status.code(), Some(2));
    assert_eq!(
        envelope(&without_identity)["error"]["code"].as_str(),
        Some("decryption_required")
    );
    assert!(!restored_data.exists());

    // The tool runs and refuses the key: that is not a missing tool, and
    // trying the same again does not help.
    let wrong = tool.path().join("no-such-identity.txt");
    let refused = postquay(
        &[
            "backup",
            "restore",
            "--config",
            config.as_str(),
            "--set",
            set_path.as_str(),
            "--decrypt-with",
            wrong.to_str().expect("identity path"),
            "--no-independent-deletions",
            "--json",
        ],
        Some(&tool_path),
    );
    let error = envelope(&refused)["error"].clone();
    assert_eq!(error["code"].as_str(), Some("decryption_failed"), "{error}");
    assert_eq!(error["retryable"], false);
    assert_eq!(refused.status.code(), Some(2));
    assert!(!restored_data.exists());

    let identity = tool.path().join("synthetic-identity.txt");
    std::fs::write(&identity, b"synthetic identity reference only").expect("identity path");
    let restored = postquay(
        &[
            "backup",
            "restore",
            "--config",
            config.as_str(),
            "--set",
            set_path.as_str(),
            "--decrypt-with",
            identity.to_str().expect("identity path"),
            "--no-independent-deletions",
            "--json",
        ],
        Some(&tool_path),
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    assert_eq!(
        restored_report(&restored)["schema_version"].as_i64(),
        Some(52)
    );
    let restored_server = TestServer::start(&restored_config, _replacement_dir);
    wait_until_ready(restored_server.address);
    let (status, bytes) = download(
        restored_server.address,
        &pilot.admin_token,
        &pilot.channel_id,
        &pilot.message_id,
        1,
    );
    assert_eq!(status, 200);
    assert_eq!(bytes, pilot.bytes);
    let _ = delete(pilot.server.address, "/v1/session", Some(&pilot.session_id));
}
/// F-042: a restore with an independent deletion log removes the purged channel
/// before the server serves a read, records the tombstone, and renames the
/// pending log to the applied log. Nothing of the channel survives.
#[test]
fn restore_applies_a_deletion_record_before_serving() {
    let pilot = pilot();
    let task = uuid::Uuid::new_v4().to_string();
    let task_path = format!("/v1/channels/{}/task-memory", pilot.channel_id);
    let share = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(), "session_id": pilot.session_id,
        "generation": 1, "task_id": task,
        "records": [{"source_event_id": uuid::Uuid::new_v4().to_string(),
                     "kind": "brief", "title": "Purge fixture", "text": "Synthetic task content"}],
    });
    let (status, body) = post(
        pilot.server.address,
        &task_path,
        &share,
        Some(&pilot.admin_token),
    );
    assert_eq!(status, 200, "{body}");
    let output_dir = private_tempdir();
    let set = created_set(&backup_create(&pilot.config, output_dir.path(), &[]));

    let log_dir = private_tempdir();
    let independent = log_dir.path().join("independent-deletions.jsonl");
    let record = json!({
        "kind": "channel_purge",
        "channel_id": pilot.channel_id,
        "org_id": ORG,
        "generation": 1,
        "archived_at": null,
        "purge_requested_at": "2026-01-01T00:00:00Z",
        "purged_at": "2026-01-01T00:00:00Z",
        "outcome": "removed",
        "audit_ref": uuid::Uuid::new_v4().to_string(),
    });
    std::fs::write(&independent, format!("{{\"version\":1}}\n{}\n", record))
        .expect("independent log");

    let (replacement_dir, restored_config, restored_data) = replacement_host();
    let restored = backup_restore(
        &restored_config,
        &set,
        &["--deletions", independent.to_str().expect("path")],
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    let report = restored_report(&restored);
    assert_eq!(report["deletions"].as_u64(), Some(1));
    assert_eq!(report["deletions_available"].as_bool(), Some(true));
    let pending = restored_data.join("pending-deletions.jsonl");
    assert!(pending.is_file(), "restore writes pending deletion records");

    let restored_server = TestServer::start(&restored_config, replacement_dir);
    wait_until_ready(restored_server.address);
    let database = restored_data.join("server.sqlite3");
    let connection = support::server::open_db(&database);
    let channel_rows: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM channels WHERE channel_id = ?1",
            [pilot.channel_id.as_str()],
            |row| row.get(0),
        )
        .expect("channel rows");
    assert_eq!(
        channel_rows, 0,
        "the purged channel row is gone before serving"
    );
    let message_rows: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            [pilot.channel_id.as_str()],
            |row| row.get(0),
        )
        .expect("message rows");
    assert_eq!(message_rows, 0);
    let task_rows: i64 = connection
        .query_row(
            "SELECT count(*) FROM shared_task_events WHERE task_id = ?1",
            [&task],
            |row| row.get(0),
        )
        .expect("shared task rows");
    assert_eq!(task_rows, 0);
    assert_eq!(
        post(
            restored_server.address,
            &task_path,
            &share,
            Some(&pilot.admin_token)
        )
        .0,
        404
    );
    let tombstones: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = ?1",
            [pilot.channel_id.as_str()],
            |row| row.get(0),
        )
        .expect("tombstones");
    assert_eq!(tombstones, 1);
    drop(connection);
    assert!(
        !restored_data.join("pending-deletions.jsonl").exists(),
        "the pending log is renamed after application"
    );
    assert!(
        restored_data.join("deletions-applied.jsonl").is_file(),
        "the applied log is kept"
    );
    assert!(
        !restored_data.join("files").join(&pilot.channel_id).exists(),
        "the purged channel's files are gone"
    );

    // The channel list no longer exposes the purged channel, and the tombstone
    // route proves the purge to the active organisation member.
    let (status, channels) = get(
        restored_server.address,
        "/v1/channels",
        Some(&pilot.admin_token),
    );
    assert_eq!(status, 200, "{channels}");
    assert!(
        !channels["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .any(|channel| channel["channel_id"].as_str() == Some(pilot.channel_id.as_str())),
        "the purged channel is not served: {channels}"
    );
    let (status, tombstone) = get(
        restored_server.address,
        &format!("/v1/channels/{}/tombstone", pilot.channel_id),
        Some(&pilot.admin_token),
    );
    assert_eq!(status, 200, "{tombstone}");
    assert_eq!(tombstone["outcome"].as_str(), Some("removed"));
}

/// F-042 finding: a restore never treats the set's own deletion log as proof of
/// the live history. Every restore requires the independently replicated log, or
/// the operator's explicit `--no-independent-deletions` acknowledgement, which is
/// reported and warned about. Supplying both is contradictory.
#[test]
fn restore_requires_an_independent_deletion_log_or_an_explicit_override() {
    let pilot = pilot();
    let output_dir = private_tempdir();
    let set = created_set(&backup_create(&pilot.config, output_dir.path(), &[]));

    // The separately replicated log: version-only because nothing was purged.
    let log_dir = private_tempdir();
    let independent = log_dir.path().join("deletions.jsonl");
    let exported = backup_deletions(&pilot.config, &independent);
    assert_eq!(
        exported.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&exported.stdout)
    );
    assert_eq!(restored_report(&exported)["deletions"].as_u64(), Some(0));

    // With neither flag the restore refuses and leaves no serveable directory.
    let (_refused_dir, refused_config, refused_data) = replacement_host();
    let refused = backup_restore(&refused_config, &set, &[]);
    assert_eq!(
        refused.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&refused.stdout)
    );
    assert_eq!(
        envelope(&refused)["error"]["code"].as_str(),
        Some("deletions_unavailable")
    );
    assert!(
        !refused_data.exists(),
        "a refused restore leaves no serveable directory"
    );

    // The documented path: the independent log is merged and reported.
    let (independent_dir, independent_config, independent_data) = replacement_host();
    let restored = backup_restore(
        &independent_config,
        &set,
        &["--deletions", independent.to_str().expect("path")],
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    let report = restored_report(&restored);
    assert_eq!(report["deletions"].as_u64(), Some(0));
    assert_eq!(report["deletions_available"].as_bool(), Some(true));
    assert_eq!(report["deletions_independent"].as_bool(), Some(true));
    assert_eq!(report["deletions_pending"].as_u64(), Some(0));
    assert!(independent_data.join("server.sqlite3").is_file());
    assert!(
        !String::from_utf8_lossy(&restored.stderr).contains("no independent deletion log"),
        "the documented path carries no unverified-history warning"
    );

    let independently_restored = TestServer::start(&independent_config, independent_dir);
    assert_eq!(
        independently_restored.readiness["deletions_unverified"],
        false
    );
    drop(independently_restored);

    // The explicit override restores, reports `deletions_independent:false` and
    // warns without naming a path, channel or content.
    let (override_dir, override_config, override_data) = replacement_host();
    let overridden = backup_restore(&override_config, &set, &["--no-independent-deletions"]);
    assert_eq!(
        overridden.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&overridden.stdout)
    );
    let report = restored_report(&overridden);
    assert_eq!(report["deletions_independent"].as_bool(), Some(false));
    assert_eq!(report["deletions_available"].as_bool(), Some(true));
    let warning = String::from_utf8_lossy(&overridden.stderr);
    assert!(
        warning.contains("no independent deletion log"),
        "the override warns the operator: {warning}"
    );
    for secret in [pilot.channel_id.as_str(), "Synthetic", BODY] {
        assert!(!warning.contains(secret), "the warning carries no {secret}");
    }
    assert!(override_data.join("server.sqlite3").is_file());
    let restored = TestServer::start(&override_config, override_dir);
    assert_eq!(restored.readiness["deletions_unverified"], true);
    let restarted = restored.restart();
    assert_eq!(restarted.readiness["deletions_unverified"], true);
    assert!(!override_data.join("pending-deletions.jsonl").exists());

    // Both flags are contradictory and refused before anything is written.
    let (_both_dir, both_config, both_data) = replacement_host();
    let both = backup_restore(
        &both_config,
        &set,
        &[
            "--deletions",
            independent.to_str().expect("path"),
            "--no-independent-deletions",
        ],
    );
    assert_eq!(both.status.code(), Some(2));
    assert_eq!(
        envelope(&both)["error"]["code"].as_str(),
        Some("invalid_backup_arguments")
    );
    assert!(!both_data.exists());

    let _ = delete(pilot.server.address, "/v1/session", Some(&pilot.session_id));
}

#[test]
fn restored_shared_task_retirement_blocks_old_content_and_replay() {
    let pilot = pilot();
    let task = uuid::Uuid::new_v4().to_string();
    let event = uuid::Uuid::new_v4().to_string();
    let endpoint = format!("/v1/channels/{}/task-memory", pilot.channel_id);
    let published = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "session_id": pilot.session_id,
        "generation": 1,
        "task_id": task,
        "records": [{"source_event_id": event, "kind": "brief",
                     "title": "Private synthetic test brief", "text": "Content removed in the test"}],
    });
    let token = Some(pilot.admin_token.as_str());
    let (status, original) = post(pilot.server.address, &endpoint, &published, token);
    assert_eq!(status, 200, "{original}");
    let (status, live_session) = get(pilot.server.address, "/v1/session", token);
    assert_eq!(status, 200, "{live_session}");
    let stable_task = uuid::Uuid::new_v4().to_string();
    let stable_brief = uuid::Uuid::new_v4().to_string();
    let stable = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "session_id": pilot.session_id,
        "generation": 1,
        "task_id": stable_task,
        "restore_epoch": live_session["task_publication_epoch"],
        "records": [{"source_event_id": stable_brief, "kind": "brief",
                     "title": "Surviving task", "text": "The replay anchor survives"}],
    });
    let (status, stable_receipt) = post(pilot.server.address, &endpoint, &stable, token);
    assert_eq!(status, 200, "{stable_receipt}");
    let updates = format!("{endpoint}/{stable_task}/updates");
    let update = |text: &str| {
        let operation = uuid::Uuid::new_v4().to_string();
        json!({
            "operation_id": operation, "session_id": pilot.session_id, "generation": 1,
            "restore_epoch": live_session["task_publication_epoch"],
            "record": {"source_event_id": operation, "kind": "progress", "text": text},
            "anchor": {"order": stable_receipt["last_order"], "event_id": stable_brief},
        })
    };
    let mut surviving_update = update("Committed before backup");
    let (status, surviving_receipt) =
        post(pilot.server.address, &updates, &surviving_update, token);
    assert_eq!(status, 200, "{surviving_receipt}");
    let output_dir = private_tempdir();
    let set = created_set(&backup_create(&pilot.config, output_dir.path(), &[]));
    let mut unsettled_update = update("Committed after backup");
    let (status, unsettled_receipt) =
        post(pilot.server.address, &updates, &unsettled_update, token);
    assert_eq!(status, 200, "{unsettled_receipt}");
    let unsettled_task = uuid::Uuid::new_v4().to_string();
    let mut unsettled = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "session_id": pilot.session_id,
        "generation": 1,
        "task_id": unsettled_task,
        "restore_epoch": live_session["task_publication_epoch"],
        "records": [{"source_event_id": uuid::Uuid::new_v4().to_string(),
                     "kind": "brief", "title": "Unconfirmed share", "text": "After the backup"}],
    });
    // The server committed this after the backup. The retry below uses the
    // same input that an origin with a lost reply would keep in its journal.
    assert_eq!(
        post(pilot.server.address, &endpoint, &unsettled, token).0,
        200
    );

    let lifecycle = format!("{endpoint}/{task}/lifecycle");
    let manage = |action: &str, preview: Option<&str>, confirm: Option<&str>| {
        post(
            pilot.server.address,
            &lifecycle,
            &json!({
                "action": action, "session_id": pilot.session_id, "preview": preview, "confirm": confirm,
            }),
            token,
        )
    };
    let (_, active) = manage("preview", None, None);
    assert_eq!(active["phase"], "active_task", "{active}");
    assert_eq!(manage("archive", None, None).1["archived"], true);
    let (status, first_preview) = manage("preview", None, None);
    assert_eq!(status, 200, "{first_preview}");
    assert_eq!(manage("reopen", None, None).0, 200);
    assert_eq!(manage("archive", None, None).0, 200);
    let (_, stale) = manage("retire", first_preview["preview"].as_str(), Some("RETIRE"));
    assert_eq!(stale["error"]["code"], "stale_preview");
    let (_, current) = manage("preview", None, None);
    let (status, retired) = manage("retire", current["preview"].as_str(), Some("RETIRE"));
    assert_eq!(status, 200, "{retired}");
    assert_eq!(retired["retired"], true);
    assert!(retired["devices"][0]["confirmed_at"].is_null());

    let log_dir = private_tempdir();
    let independent = log_dir.path().join("deletions.jsonl");
    assert!(
        backup_deletions(&pilot.config, &independent)
            .status
            .success()
    );
    let log = std::fs::read_to_string(&independent).expect("deletion log");
    assert!(log.contains("task_retired"));
    assert!(log.contains(&task));
    assert!(!log.contains("Content removed in the test"));
    let (replacement, config, data) = replacement_host();
    let restored = backup_restore(
        &config,
        &set,
        &[
            "--deletions",
            independent.to_str().expect("deletion log path"),
        ],
    );
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    let server = TestServer::start(&config, replacement);
    wait_until_ready(server.address);
    let db = support::server::open_db(data.join("server.sqlite3"));
    let agent: String = db
        .query_row(
            "SELECT agent_id FROM agent_sessions WHERE session_id = ?1",
            [&pilot.session_id],
            |row| row.get(0),
        )
        .expect("original session agent");
    let new_session = create_session(&server, &pilot.admin_token, &pilot.channel_id, &agent);
    let session = new_session["session_id"]
        .as_str()
        .expect("restored session");
    let (status, restored_session) = get(server.address, "/v1/session", token);
    assert_eq!(status, 200, "{restored_session}");
    assert_ne!(
        restored_session["task_publication_epoch"],
        live_session["task_publication_epoch"]
    );
    unsettled["session_id"] = json!(session);
    let (status, refused) = post(server.address, &endpoint, &unsettled, token);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"], "server_regression");
    let republished: i64 = db
        .query_row(
            "SELECT count(*) FROM shared_task_events WHERE task_id = ?1",
            [&unsettled_task],
            |row| row.get(0),
        )
        .expect("restored task events");
    assert_eq!(republished, 0);

    surviving_update["session_id"] = json!(session);
    let (status, replayed) = post(server.address, &updates, &surviving_update, token);
    assert_eq!(status, 200, "{replayed}");
    assert_eq!(replayed, surviving_receipt);
    unsettled_update["session_id"] = json!(session);
    let (status, refused) = post(server.address, &updates, &unsettled_update, token);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"], "server_regression");
    let (status, view) = get(
        server.address,
        &format!("{endpoint}?task_id={stable_task}&session_id={session}"),
        token,
    );
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["events"].as_array().expect("visible history").len(), 2);

    let (status, view) = get(
        server.address,
        &format!("{endpoint}?task_id={task}&session_id={session}&include_conflicts=true"),
        token,
    );
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["task_id"], task);
    assert_eq!(view["events"], json!([]));
    assert_eq!(view["retired_at"], retired["retired_at"]);
    let mut replay = published;
    replay["session_id"] = json!(session);
    let (_, refused) = post(server.address, &endpoint, &replay, token);
    assert_eq!(refused["error"]["code"], "content_unavailable");
    let payload: String = db
        .query_row(
            "SELECT record_json FROM shared_task_events WHERE task_id = ?1",
            [&task],
            |row| row.get(0),
        )
        .expect("retired record envelope");
    assert_eq!(payload, "{}");
}

#[test]
fn fleet_role_race_and_restore_preserve_the_winning_lease() {
    let (server, config) = start();
    let admin = access(&exchange(&server, "subject-a", "home-a"));
    let other_session = exchange(&server, "subject-b", "home-b");
    let other = access(&other_session);
    let endpoint = "/v1/projects/fleet";
    let (status, created) = post(
        server.address,
        endpoint,
        &json!({
            "action": "create", "project": "fixture-fleet", "agent": "operator",
        }),
        Some(&admin),
    );
    assert_eq!(status, 200, "{created}");
    let channel = created["default_channel"]["channel_id"].as_str().unwrap();
    let (status, hidden) = post(
        server.address,
        &format!("/v1/channels/{channel}/join"),
        &json!({"agent_name": "guest"}),
        Some(&other),
    );
    assert_eq!(status, 404, "{hidden}");
    let (status, view) = post(
        server.address,
        endpoint,
        &json!({
            "action": "grant", "project": "fixture-fleet", "member_account": account(&other_session),
        }),
        Some(&admin),
    );
    assert_eq!(status, 200, "{view}");
    let address = server.address;
    let arrivals = std::sync::Barrier::new(2);
    let resume = "codex resume session-fixture  --  keep-spaces";
    let register = |token: &str| {
        arrivals.wait();
        post(
            address,
            endpoint,
            &json!({
                "action": "register", "project": "fixture-fleet", "role": "build",
                "repo": "acme-tools", "harness": "codex", "worktree_path": "/test/worktree",
                "branch": "feature/synthetic", "resume_command": resume,
            }),
            Some(token),
        )
    };
    let ((a, view_a), (b, view_b)) = std::thread::scope(|scope| {
        let first = scope.spawn(|| register(&admin));
        let second = scope.spawn(|| register(&other));
        (first.join().unwrap(), second.join().unwrap())
    });
    let (winner, loser, machine) = match (a, b) {
        (200, 409) => (view_a, view_b, "home-a"),
        (409, 200) => (view_b, view_a, "home-b"),
        _ => panic!("unexpected results {a} {view_a}; {b} {view_b}"),
    };
    assert_eq!(loser["error"]["code"], "role_held");
    assert_eq!(winner["roles"][0]["machine_name"], machine);
    assert_eq!(winner["roles"][0]["lease_epoch"], 1);
    assert_eq!(winner["roles"][0]["resume_command"], resume);

    let backup_dir = private_tempdir();
    let set = created_set(&backup_create(&config, backup_dir.path(), &[]));
    let deletions = backup_dir.path().join("deletions.jsonl");
    assert!(backup_deletions(&config, &deletions).status.success());
    let (directory, restored_config, _) = replacement_host();
    let restored = backup_restore(
        &restored_config,
        &set,
        &["--deletions", deletions.to_str().unwrap()],
    );
    assert_eq!(restored_report(&restored)["schema_version"], 52);
    let restored_server = TestServer::start(&restored_config, directory);
    wait_until_ready(restored_server.address);
    let token = access(&exchange(&restored_server, "subject-a", "restore-operator"));
    let (status, restored) = post(
        restored_server.address,
        endpoint,
        &json!({"action": "view", "project": "fixture-fleet"}),
        Some(&token),
    );
    assert_eq!(status, 200, "{restored}");
    assert_eq!(restored["project_id"], winner["project_id"]);
    assert_eq!(restored["roles"], winner["roles"]);
}

#[test]
fn fleet_standby_requires_grace_rank_and_no_active_build() {
    let (server, _) = start();
    let admin = access(&exchange(&server, "subject-a", "coordinator"));
    let deputy = access(&exchange(&server, "subject-a", "deputy"));
    let standby = access(&exchange(&server, "subject-a", "standby"));
    let fleet =
        |token: &str, body: Value| post(server.address, "/v1/projects/fleet", &body, Some(token));
    let action = |token: &str, operation: Value| {
        fleet(
            token,
            json!({"action": "mobility", "project": "standby-fleet", "operation": operation}),
        )
    };
    let (status, view) = fleet(
        &admin,
        json!({"action": "create", "project": "standby-fleet", "agent": "operator"}),
    );
    assert_eq!(status, 200, "{view}");
    let restore_epoch = view["restore_epoch"].clone();
    for (token, role) in [(&admin, "infra"), (&deputy, "build"), (&standby, "docs")] {
        let (status, view) = fleet(
            token,
            json!({
                "action": "register", "project": "standby-fleet", "role": role,
                "repo": role, "harness": "codex", "worktree_path": format!("/fixture/{role}"),
                "resume_command": "postquay run codex",
            }),
        );
        assert_eq!(status, 200, "{view}");
    }
    let (status, view) = action(
        &admin,
        json!({
            "kind": "configure", "role": "infra", "deputies": ["build", "docs"], "standby": true,
            "standby_grace_seconds": 120,
        }),
    );
    assert_eq!(status, 200, "{view}");
    let db = server.open_db();
    db.execute("UPDATE role_leases SET last_heartbeat_utc = '2020-01-01T00:00:00Z' WHERE role_name = 'infra'", []).unwrap();
    let (status, view) = fleet(
        &deputy,
        json!({"action": "view", "project": "standby-fleet"}),
    );
    assert_eq!(status, 200, "{view}");
    let revision = view["coordinator"]["coordinator_revision"]
        .as_i64()
        .unwrap();
    assert_eq!(revision, 2);
    let claim = |token: &str, role: &str| {
        action(
            token,
            json!({
                "kind": "standby", "expected_revision": revision,
                "fence": {"role": role, "lease_epoch": 1, "restore_epoch": restore_epoch},
            }),
        )
    };
    assert_eq!(claim(&deputy, "build").0, 403);
    db.execute(
        "UPDATE fleet_coordinators SET offline_since = '2020-01-01T00:00:00Z'",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE role_leases SET active_job_summary = 'synthetic build' WHERE role_name = 'build'",
        [],
    )
    .unwrap();
    assert_eq!(claim(&deputy, "build").0, 403);
    db.execute(
        "UPDATE role_leases SET active_job_summary = NULL WHERE role_name = 'build'",
        [],
    )
    .unwrap();
    assert_eq!(claim(&standby, "docs").0, 403);
    let (status, promoted) = claim(&deputy, "build");
    assert_eq!(status, 200, "{promoted}");
    assert_eq!(promoted["coordinator_revision"], 3);
    assert_eq!(promoted["role"], "build");
    assert_eq!(claim(&standby, "docs").0, 409);
}
