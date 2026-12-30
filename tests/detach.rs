//! F-039 local detach, pending-work settlement, cache removal and reattach at
//! the daemon boundary.
//!
//! A disposable home is created by the real `postquay service start` binary and
//! then seeded directly with synthetic journal rows (schema 11). No profile
//! credential, keyring, live server or real channel is used. The profile is
//! signed out, so no worker or network call can run during a detach. macOS and
//! Windows native acceptance is deferred to F-065.

#![cfg(unix)]

mod support;
use support::agent::scratch;

use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

const PROFILE_ID: &str = "00000000-0000-4000-8000-0000000000f1";
const DEVICE_ID: &str = "00000000-0000-4000-8000-0000000000d1";
const ACCOUNT_ID: &str = "00000000-0000-4000-8000-0000000000a1";
const CHANNEL_ID: &str = "00000000-0000-4000-8000-0000000000c1";
const REMOTE_CHANNEL_ID: &str = "00000000-0000-4000-8000-0000000000c2";
const AGENT_ID: &str = "00000000-0000-4000-8000-0000000000a2";
const MESSAGE_ID: &str = "00000000-0000-4000-8000-0000000000e1";
const TIMESTAMP: &str = "2026-01-01T00:00:00Z";

fn home(name: &str) -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let path = scratch::dir(format!(
        "pq-detach-{name}-{}-{}",
        std::process::id(),
        &id[..8]
    ));
    fs::create_dir_all(&path).expect("state dir");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    path
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.env("POSTQUAY_HOME", home).env("BROWSER", "true");
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home).args(args).output().expect("run postquay")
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

fn start(home: &Path) -> ServiceGuard {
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
        sleep(Duration::from_millis(25));
    }
}

fn stop(home: &Path, mut guard: ServiceGuard) {
    assert!(run(home, &["service", "stop"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if guard.child.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = guard.child.kill();
            panic!("service did not exit");
        }
        sleep(Duration::from_millis(25));
    }
}

fn raw_request(home: &Path, command: &str, fields: Value) -> Value {
    let request_id = Uuid::new_v4().to_string();
    let mut body = fields.as_object().cloned().unwrap_or_default();
    body.insert("version".into(), json!(1));
    body.insert("request_id".into(), json!(request_id));
    body.insert("command".into(), json!(command));
    let mut stream = UnixStream::connect(home.join("service.sock")).expect("connect service");
    stream
        .write_all(Value::Object(body).to_string().as_bytes())
        .expect("write request");
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("shutdown");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read response");
    serde_json::from_slice(&response).unwrap_or_else(|error| {
        panic!(
            "invalid response {:?}: {error}",
            String::from_utf8_lossy(&response)
        )
    })
}

fn open(home: &Path) -> rusqlite::Connection {
    support::server::open_db(home.join("journal.sqlite"))
}

fn seed_profile(connection: &rusqlite::Connection) {
    connection
        .execute(
            "INSERT INTO profiles
             (profile_id, name, origin, organisation_id, organisation_name, subject,
              account_id, device_id, credential_ref, desired_state, observed_state,
              last_error, created_at, updated_at)
             VALUES (?1, 'ops', 'https://comms.example.test',
                     '00000000-0000-4000-8000-000000000001', 'Synthetic', 'subject',
                     ?2, ?3, NULL, 'signed_out', 'signed_out', NULL, ?4, ?4)",
            rusqlite::params![PROFILE_ID, ACCOUNT_ID, DEVICE_ID, TIMESTAMP],
        )
        .expect("profile");
}

fn seed_channel(
    connection: &rusqlite::Connection,
    home: &Path,
    remote: bool,
    name: &str,
) -> String {
    let channel_id = if remote {
        CHANNEL_ID.to_owned()
    } else {
        Uuid::new_v4().to_string()
    };
    let profile = remote.then_some(PROFILE_ID);
    let remote_id = remote.then_some(REMOTE_CHANNEL_ID);
    connection
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, last_error, created_at, updated_at, profile_id,
              remote_channel_id, remote_operation_id, remote_agent_name,
              remote_visibility, detached_at, cache_cleared_at)
             VALUES (?1, 7, ?2, 'stopped', 'offline', 0, NULL, ?3, ?3, ?4,
                     ?5, NULL, ?6, 'team_open', NULL, NULL)",
            rusqlite::params![
                channel_id,
                name,
                TIMESTAMP,
                profile,
                remote_id,
                remote.then_some("infra")
            ],
        )
        .expect("channel");
    let agent_id = if remote {
        AGENT_ID.to_owned()
    } else {
        Uuid::new_v4().to_string()
    };
    connection
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![agent_id, if remote { "infra" } else { "local" }, TIMESTAMP],
        )
        .expect("agent");
    connection
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES (?1, ?2, ?3, ?4, 3, ?5)",
            rusqlite::params![
                channel_id,
                agent_id,
                if remote { "infra" } else { "local" },
                TIMESTAMP,
                if remote { "remote_self" } else { "local" }
            ],
        )
        .expect("membership");
    if remote {
        let root = home.join(format!("workspace-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("workspace");
        let canonical = fs::canonicalize(&root).expect("canonical");
        connection
            .execute(
                "INSERT INTO bindings
                 (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                rusqlite::params![
                    Uuid::new_v4().to_string(),
                    channel_id,
                    agent_id,
                    canonical.to_str().expect("root"),
                    TIMESTAMP
                ],
            )
            .expect("binding");
        connection
            .execute(
                "INSERT INTO sync_cursors
                 (channel_id, device_id, last_seq, snapshot_head, snapshot_generation,
                  state, last_error, updated_at)
                 VALUES (?1, ?2, 5, NULL, NULL, 'idle', NULL, ?3)",
                rusqlite::params![channel_id, DEVICE_ID, TIMESTAMP],
            )
            .expect("cursor");
    }
    channel_id
}

fn seed_message(connection: &rusqlite::Connection, channel_id: &str, message_id: &str) {
    connection
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body,
              manifest_digest, created_at)
             VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, 'hello', 'body',
                     NULL, ?4)",
            rusqlite::params![channel_id, message_id, AGENT_ID, TIMESTAMP],
        )
        .expect("message");
    connection
        .execute(
            "INSERT INTO events
             (channel_id, sequence, event_id, kind, actor_agent_id, generation,
              created_at, payload)
             VALUES (?1, 1, ?2, 'message_published', ?3, 7, ?4, '{}')",
            rusqlite::params![channel_id, Uuid::new_v4().to_string(), AGENT_ID, TIMESTAMP],
        )
        .expect("event");
}

fn seed_outbox(
    connection: &rusqlite::Connection,
    channel_id: &str,
    operation_id: &str,
    message_id: &str,
    state: &str,
    staged_files: &str,
    payload: &str,
) {
    connection
        .execute(
            "INSERT INTO outbox
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, retry_at, expires_at, result,
              created_at, updated_at, remote_seq, allow_queue, queued_at,
              uncertain_since, payload)
             VALUES (?1, ?2, ?3, ?4, 7, ?5, ?6, ?7, NULL, NULL, NULL, ?8, ?8,
                     NULL, 1, ?8, ?9, ?10)",
            rusqlite::params![
                channel_id,
                AGENT_ID,
                operation_id,
                message_id,
                "a".repeat(64),
                staged_files,
                state,
                TIMESTAMP,
                (state == "uncertain").then_some(TIMESTAMP),
                payload
            ],
        )
        .expect("outbox");
}

fn seed_held(
    connection: &rusqlite::Connection,
    channel_id: &str,
    operation_id: &str,
    message_id: &str,
    reason: &str,
    payload: &str,
) {
    connection
        .execute(
            "INSERT INTO held_drafts
             (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, payload, reason, held_at)
             VALUES ((SELECT 1000 + COUNT(*) FROM held_drafts), ?1, ?2, ?3, ?4, 7, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                channel_id,
                AGENT_ID,
                operation_id,
                message_id,
                "b".repeat(64),
                payload,
                reason,
                TIMESTAMP
            ],
        )
        .expect("held draft");
}

fn seed_spool(
    connection: &rusqlite::Connection,
    home: &Path,
    channel_id: &str,
    spool_id: &str,
    operation_id: &str,
) {
    connection
        .execute(
            "INSERT INTO spool_files
             (spool_id, channel_id, profile_id, name, size_bytes, sha256,
              state, created_at, staged_at)
             VALUES (?1, ?2, ?3, 'report.txt', 4, ?4, 'staged', ?5, ?5)",
            rusqlite::params![spool_id, channel_id, PROFILE_ID, "c".repeat(64), TIMESTAMP],
        )
        .expect("spool row");
    connection
        .execute(
            "INSERT INTO upload_progress
             (channel_id, sender_agent_id, operation_id, manifest_index, upload_id,
              spool_id, name, size_bytes, sha256, offset, state, expires_at,
              updated_at)
             VALUES (?1, ?2, ?3, 1, NULL, ?4, 'report.txt', 4, ?5, 0, 'reserved',
                     NULL, ?6)",
            rusqlite::params![
                channel_id,
                AGENT_ID,
                operation_id,
                spool_id,
                "c".repeat(64),
                TIMESTAMP
            ],
        )
        .expect("upload progress");
    fs::create_dir_all(home.join("spool")).expect("spool dir");
    fs::write(home.join("spool").join(spool_id), b"data").expect("spool file");
}

fn seed_cache(connection: &rusqlite::Connection, home: &Path, channel_id: &str, message_id: &str) {
    let attachment = home
        .join("cache")
        .join("attachments")
        .join(channel_id)
        .join(message_id)
        .join("1");
    fs::create_dir_all(attachment.parent().expect("parent")).expect("cache dir");
    fs::write(&attachment, b"data").expect("cache file");
    let quarantine = home
        .join("cache")
        .join("quarantine")
        .join(channel_id)
        .join(message_id)
        .join("1.nonce");
    fs::create_dir_all(quarantine.parent().expect("parent")).expect("quarantine dir");
    fs::write(&quarantine, b"bad").expect("quarantine file");
    let temp = home
        .join("cache")
        .join("tmp")
        .join(channel_id)
        .join("nonce");
    fs::create_dir_all(temp.parent().expect("parent")).expect("temp dir");
    fs::write(&temp, b"partial").expect("temp file");
    connection
        .execute(
            "INSERT INTO message_attachments
             (channel_id, message_id, attachment_index, origin, name, size_bytes,
              sha256, spool_id, blob_id, cache_path, verification_state, error,
              verified_at, created_at, download_offset)
             VALUES (?1, ?2, 1, 'remote', 'report.txt', 4, ?3, NULL, ?4, ?5,
                     'verified', NULL, ?6, ?6, 0)",
            rusqlite::params![
                channel_id,
                message_id,
                "d".repeat(64),
                Uuid::new_v4().to_string(),
                attachment.to_str().expect("cache path"),
                TIMESTAMP
            ],
        )
        .expect("attachment");
}

fn count(home: &Path, table: &str, channel_id: &str) -> i64 {
    open(home)
        .query_row(
            &format!("SELECT count(*) FROM {table} WHERE channel_id = ?1"),
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("count")
}

fn channel_state(home: &Path, channel_id: &str) -> (String, String, Option<String>, i64) {
    open(home)
        .query_row(
            "SELECT desired_state, observed_state, detached_at, generation
             FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("channel state")
}

fn wait_for_absence(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if !path.exists() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("file still exists: {}", path.display());
        }
        sleep(Duration::from_millis(25));
    }
}

#[test]
fn a_local_detach_persists_without_changing_remote_identity_or_history() {
    let home_a = home("a");
    let home_b = home("b");
    let guard_a = start(&home_a);
    {
        let connection = open(&home_a);
        seed_profile(&connection);
        seed_channel(&connection, &home_a, true, "pilot");
        seed_message(&connection, CHANNEL_ID, MESSAGE_ID);
        seed_cache(&connection, &home_a, CHANNEL_ID, MESSAGE_ID);
    }
    let guard_b = start(&home_b);
    {
        let connection = open(&home_b);
        seed_profile(&connection);
        seed_channel(&connection, &home_b, true, "pilot");
        seed_message(&connection, CHANNEL_ID, MESSAGE_ID);
    }

    let detached = raw_request(
        &home_a,
        "channel_detach",
        json!({"channel": "pilot", "profile": "ops"}),
    );
    assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
    assert_eq!(detached["data"]["detached"].as_bool(), Some(true));
    assert_eq!(
        detached["data"]["remote_channel_id"].as_str(),
        Some(REMOTE_CHANNEL_ID)
    );
    assert_eq!(detached["data"]["generation"].as_i64(), Some(7));

    let (desired, observed, detached_at, generation) = channel_state(&home_a, CHANNEL_ID);
    assert_eq!(desired, "stopped");
    assert_eq!(observed, "detached");
    assert!(detached_at.is_some());
    assert_eq!(generation, 7, "detach never changes the channel generation");
    assert_eq!(count(&home_a, "bindings", CHANNEL_ID), 0);
    assert_eq!(count(&home_a, "messages", CHANNEL_ID), 1);
    assert_eq!(count(&home_a, "events", CHANNEL_ID), 1);
    let remote: Option<String> = open(&home_a)
        .query_row(
            "SELECT remote_channel_id FROM channels WHERE channel_id = ?1",
            rusqlite::params![CHANNEL_ID],
            |row| row.get(0),
        )
        .expect("remote id");
    assert_eq!(remote.as_deref(), Some(REMOTE_CHANNEL_ID));

    // The second home still has the same membership and cursor: detach is local.
    let (desired_b, observed_b, detached_b, _) = channel_state(&home_b, CHANNEL_ID);
    assert_eq!(desired_b, "stopped");
    assert_eq!(observed_b, "offline");
    assert_eq!(detached_b, None);
    assert_eq!(count(&home_b, "bindings", CHANNEL_ID), 1);
    let cursor: i64 = open(&home_b)
        .query_row(
            "SELECT last_seq FROM sync_cursors WHERE channel_id = ?1",
            rusqlite::params![CHANNEL_ID],
            |row| row.get(0),
        )
        .expect("cursor");
    assert_eq!(cursor, 5);

    stop(&home_a, guard_a);
    // Nobody asked to remove the files, and the service ended its file work.
    let cached = home_a
        .join("cache/attachments")
        .join(CHANNEL_ID)
        .join(MESSAGE_ID)
        .join("1");
    assert!(cached.exists(), "a downloaded file stays");
    let guard_a = start(&home_a);
    let list = ok(&home_a, &["channel", "list", "--all"]);
    let channel = list["data"]["channels"]
        .as_array()
        .expect("channels")
        .iter()
        .find(|channel| channel["channel_id"].as_str() == Some(CHANNEL_ID))
        .expect("detached channel listed");
    assert_eq!(channel["observed"].as_str(), Some("detached"));
    assert_eq!(channel["binding_count"].as_u64(), Some(0));
    assert!(channel["detached_at"].as_str().is_some());
    assert_eq!(channel["generation"].as_i64(), Some(7));

    // A repeated stop is idempotent and must not erase the detached marker.
    let stopped = raw_request(
        &home_a,
        "channel_stop",
        json!({"channel": "pilot", "profile": "ops"}),
    );
    assert_eq!(stopped["ok"].as_bool(), Some(true), "{stopped}");
    assert_eq!(channel_state(&home_a, CHANNEL_ID).1, "detached");

    stop(&home_a, guard_a);
    stop(&home_b, guard_b);
    let _ = fs::remove_dir_all(&home_a);
    let _ = fs::remove_dir_all(&home_b);
}

#[test]
fn pending_work_refuses_and_keep_held_preserves_rows_and_spool() {
    let home = home("keep");
    let guard = start(&home);
    let queued = Uuid::new_v4().to_string();
    let uncertain = Uuid::new_v4().to_string();
    let existing_held = Uuid::new_v4().to_string();
    let spool = Uuid::new_v4().to_string();
    {
        let connection = open(&home);
        seed_profile(&connection);
        seed_channel(&connection, &home, true, "pilot");
        let manifest = json!([{
            "spool_id": spool,
            "index": 1,
            "name": "report.txt",
            "size_bytes": 4,
            "sha256": "c".repeat(64),
        }])
        .to_string();
        let payload = json!({
            "kind": "status",
            "subject": "queued",
            "body": "pending body",
            "staged_files": serde_json::from_str::<Value>(&manifest).unwrap(),
        })
        .to_string();
        seed_outbox(
            &connection,
            CHANNEL_ID,
            &queued,
            &Uuid::new_v4().to_string(),
            "queued",
            &manifest,
            &payload,
        );
        seed_outbox(
            &connection,
            CHANNEL_ID,
            &uncertain,
            &Uuid::new_v4().to_string(),
            "uncertain",
            &manifest,
            &payload,
        );
        seed_held(
            &connection,
            CHANNEL_ID,
            &existing_held,
            &Uuid::new_v4().to_string(),
            "stale_generation",
            &payload,
        );
        seed_spool(&connection, &home, CHANNEL_ID, &spool, &queued);
    }

    let refused = raw_request(
        &home,
        "channel_detach",
        json!({"channel": "pilot", "profile": "ops"}),
    );
    assert_eq!(refused["ok"].as_bool(), Some(false), "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("pending_work"));
    assert_eq!(refused["error"]["details"]["queued"].as_i64(), Some(1));
    assert_eq!(refused["error"]["details"]["uncertain"].as_i64(), Some(1));
    assert_eq!(refused["error"]["details"]["held"].as_i64(), Some(1));
    assert_eq!(count(&home, "bindings", CHANNEL_ID), 1);

    let detached = raw_request(
        &home,
        "channel_detach",
        json!({
            "channel": "pilot",
            "profile": "ops",
            "keep_held": true,
        }),
    );
    assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
    assert_eq!(count(&home, "outbox", CHANNEL_ID), 0);
    assert_eq!(count(&home, "held_drafts", CHANNEL_ID), 3);
    assert_eq!(count(&home, "upload_progress", CHANNEL_ID), 1);
    assert_eq!(count(&home, "spool_files", CHANNEL_ID), 1);
    let reasons: Vec<(String, String)> = {
        let connection = open(&home);
        let mut statement = connection
            .prepare(
                "SELECT operation_id, reason FROM held_drafts
                 WHERE channel_id = ?1 ORDER BY operation_id",
            )
            .expect("prepare");
        statement
            .query_map(rusqlite::params![CHANNEL_ID], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    assert!(
        reasons
            .iter()
            .any(|(operation, reason)| operation == &queued && reason == "channel_detached")
    );
    assert!(
        reasons
            .iter()
            .any(|(operation, reason)| operation == &uncertain && reason == "channel_detached")
    );
    assert!(
        reasons
            .iter()
            .any(|(operation, reason)| operation == &existing_held && reason == "stale_generation")
    );
    let stored: String = open(&home)
        .query_row(
            "SELECT payload FROM held_drafts WHERE operation_id = ?1",
            rusqlite::params![queued],
            |row| row.get(0),
        )
        .expect("payload");
    assert!(stored.contains("pending body"));
    assert!(stored.contains("report.txt"));
    assert!(home.join("spool").join(&spool).exists());
    assert_eq!(channel_state(&home, CHANNEL_ID).1, "detached");

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn discard_pending_removes_rows_spool_and_upload_progress() {
    let home = home("discard");
    let guard = start(&home);
    let queued = Uuid::new_v4().to_string();
    let held = Uuid::new_v4().to_string();
    let spool = Uuid::new_v4().to_string();
    {
        let connection = open(&home);
        seed_profile(&connection);
        seed_channel(&connection, &home, true, "pilot");
        let manifest = json!([{
            "spool_id": spool,
            "index": 1,
            "name": "report.txt",
            "size_bytes": 4,
            "sha256": "c".repeat(64),
        }])
        .to_string();
        let payload = json!({
            "kind": "status",
            "subject": "queued",
            "body": "discard me",
            "staged_files": serde_json::from_str::<Value>(&manifest).unwrap(),
        })
        .to_string();
        seed_outbox(
            &connection,
            CHANNEL_ID,
            &queued,
            &Uuid::new_v4().to_string(),
            "queued",
            &manifest,
            &payload,
        );
        seed_held(
            &connection,
            CHANNEL_ID,
            &held,
            &Uuid::new_v4().to_string(),
            "channel_detached",
            &payload,
        );
        seed_spool(&connection, &home, CHANNEL_ID, &spool, &queued);
    }

    let detached = raw_request(
        &home,
        "channel_detach",
        json!({
            "channel": "pilot",
            "profile": "ops",
            "discard_pending": true,
        }),
    );
    assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
    assert_eq!(count(&home, "outbox", CHANNEL_ID), 0);
    assert_eq!(count(&home, "held_drafts", CHANNEL_ID), 0);
    assert_eq!(count(&home, "upload_progress", CHANNEL_ID), 0);
    assert_eq!(count(&home, "spool_files", CHANNEL_ID), 0);
    wait_for_absence(&home.join("spool").join(&spool));
    assert_eq!(count(&home, "bindings", CHANNEL_ID), 0);
    assert_eq!(channel_state(&home, CHANNEL_ID).1, "detached");

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn export_writes_owner_only_files_and_alone_still_refuses() {
    let home = home("export");
    let guard = start(&home);
    let queued = Uuid::new_v4().to_string();
    let message = Uuid::new_v4().to_string();
    {
        let connection = open(&home);
        seed_profile(&connection);
        seed_channel(&connection, &home, true, "pilot");
        let payload = json!({
            "kind": "status",
            "subject": "export me",
            "body": "export body",
            "recipient": null,
            "staged_files": [],
        })
        .to_string();
        seed_outbox(
            &connection,
            CHANNEL_ID,
            &queued,
            &message,
            "queued",
            "[]",
            &payload,
        );
    }
    // The service has a working folder of its own.
    let relative = raw_request(
        &home,
        "channel_detach",
        json!({"channel": "pilot", "profile": "ops", "export": "export"}),
    );
    assert_eq!(
        relative["error"]["code"].as_str(),
        Some("invalid_request"),
        "{relative}"
    );
    let export = home.join("export");
    let refused = raw_request(
        &home,
        "channel_detach",
        json!({
            "channel": "pilot",
            "profile": "ops",
            "export": export.to_str().expect("export path"),
        }),
    );
    assert_eq!(refused["error"]["code"].as_str(), Some("pending_work"));
    let file = export.join(format!("{queued}.json"));
    assert!(file.exists(), "export writes before refusing");
    let mode = fs::metadata(&file).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = fs::metadata(&export).expect("dir").permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    let exported: Value =
        serde_json::from_str(&fs::read_to_string(&file).expect("read export")).expect("json");
    assert_eq!(exported["operation_id"].as_str(), Some(queued.as_str()));
    assert_eq!(exported["message_id"].as_str(), Some(message.as_str()));
    assert_eq!(exported["body"].as_str(), Some("export body"));
    assert!(exported["staged_files"].is_array());
    let text = fs::read_to_string(&file).expect("read");
    for forbidden in ["token", "secret", "credential", "refresh"] {
        assert!(!text.contains(forbidden), "export leaked {forbidden}");
    }
    assert_eq!(count(&home, "bindings", CHANNEL_ID), 1);

    let detached = raw_request(
        &home,
        "channel_detach",
        json!({
            "channel": "pilot",
            "profile": "ops",
            "export": export.to_str().expect("export path"),
            "keep_held": true,
        }),
    );
    assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
    assert_eq!(detached["data"]["exported"].as_i64(), Some(1));
    assert_eq!(count(&home, "held_drafts", CHANNEL_ID), 1);

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn remove_cache_clears_rows_and_resets_the_cursor_before_reattach() {
    let home = home("cache");
    let guard = start(&home);
    let spool = Uuid::new_v4().to_string();
    let operation = Uuid::new_v4().to_string();
    {
        let connection = open(&home);
        seed_profile(&connection);
        seed_channel(&connection, &home, true, "pilot");
        // A peer with full history must not pull the reset below this device's
        // own visible_from_seq (3).
        let peer = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'peer', ?2)",
                rusqlite::params![peer, TIMESTAMP],
            )
            .expect("peer agent");
        connection
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
                 VALUES (?1, ?2, 'peer', ?3, 1, 'remote_peer')",
                rusqlite::params![CHANNEL_ID, peer, TIMESTAMP],
            )
            .expect("peer membership");
        seed_message(&connection, CHANNEL_ID, MESSAGE_ID);
        seed_cache(&connection, &home, CHANNEL_ID, MESSAGE_ID);
        seed_spool(&connection, &home, CHANNEL_ID, &spool, &operation);
        // An accepted outbox row is history, not pending work.
        seed_outbox(
            &connection,
            CHANNEL_ID,
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
            "accepted",
            "[]",
            "{}",
        );
    }

    let detached = raw_request(
        &home,
        "channel_detach",
        json!({
            "channel": "pilot",
            "profile": "ops",
            "remove_cache": true,
        }),
    );
    assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
    assert_eq!(detached["data"]["cache_cleared"].as_bool(), Some(true));
    assert_eq!(count(&home, "messages", CHANNEL_ID), 0);
    assert_eq!(count(&home, "events", CHANNEL_ID), 0);
    assert_eq!(count(&home, "message_attachments", CHANNEL_ID), 0);
    assert_eq!(count(&home, "upload_progress", CHANNEL_ID), 0);
    assert_eq!(count(&home, "spool_files", CHANNEL_ID), 0);
    assert_eq!(count(&home, "outbox", CHANNEL_ID), 0);
    wait_for_absence(&home.join("spool").join(&spool));
    wait_for_absence(
        &home
            .join("cache")
            .join("attachments")
            .join(CHANNEL_ID)
            .join(MESSAGE_ID)
            .join("1"),
    );
    wait_for_absence(
        &home
            .join("cache")
            .join("quarantine")
            .join(CHANNEL_ID)
            .join(MESSAGE_ID)
            .join("1.nonce"),
    );
    wait_for_absence(
        &home
            .join("cache")
            .join("tmp")
            .join(CHANNEL_ID)
            .join("nonce"),
    );
    let (last_seq, snapshot_head, snapshot_generation, state): (
        i64,
        Option<i64>,
        Option<i64>,
        String,
    ) = open(&home)
        .query_row(
            "SELECT last_seq, snapshot_head, snapshot_generation, state
             FROM sync_cursors WHERE channel_id = ?1",
            rusqlite::params![CHANNEL_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("cursor");
    assert_eq!(last_seq, 2, "visible_from_seq 3 resets to 2");
    assert_eq!(snapshot_head, None);
    assert_eq!(snapshot_generation, None);
    assert_eq!(state, "snapshot");

    let start_refused = raw_request(
        &home,
        "channel_start",
        json!({"channel": "pilot", "profile": "ops"}),
    );
    assert_eq!(
        start_refused["error"]["code"].as_str(),
        Some("channel_detached")
    );

    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    // With no folder named, it is the one where the command is typed.
    let reattach = |more: &[&str]| -> Value {
        let given = ["channel", "reattach", "--profile", "ops", "--channel"];
        let output = command(&home)
            .args([&given[..], &["pilot", "--yes", "--json"], more].concat())
            .current_dir(&workspace)
            .output()
            .expect("run postquay");
        serde_json::from_slice(&output.stdout).expect("an envelope")
    };
    let detach_again = || {
        let fields = json!({"channel": "pilot", "profile": "ops"});
        let detached = raw_request(&home, "channel_detach", fields);
        assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
    };
    let folder = fs::canonicalize(&workspace).expect("workspace");
    // A channel that was joined, not made here, has no agent on record. One that
    // was made here may have an agent with another name by now.
    for on_record in [None, Some("former")] {
        open(&home)
            .execute("UPDATE channels SET remote_agent_name = ?1", [on_record])
            .expect("agent on record");
        let reattached = reattach(&[]);
        assert_eq!(reattached["ok"].as_bool(), Some(true), "{reattached}");
        assert_eq!(reattached["data"]["root"].as_str(), folder.to_str());
        assert_eq!(reattached["data"]["reattached"].as_bool(), Some(true));
        detach_again();
    }
    // With two agents of this person nobody can know which one is meant.
    let second = Uuid::new_v4().to_string();
    open(&home)
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at) VALUES (?1, 'second', ?2)",
            [&second, TIMESTAMP],
        )
        .expect("agent");
    open(&home)
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES (?1, ?2, 'second', ?3, 3, 'remote_self')",
            [CHANNEL_ID, &second, TIMESTAMP],
        )
        .expect("membership");
    let refused = reattach(&[]);
    assert_eq!(refused["error"]["code"], "ambiguous_binding", "{refused}");
    let agents = &refused["error"]["details"]["agents"];
    assert_eq!(*agents, json!(["infra", "second"]));
    let reattached = reattach(&["--agent", "infra"]);
    assert_eq!(reattached["ok"].as_bool(), Some(true), "{reattached}");
    assert_eq!(count(&home, "bindings", CHANNEL_ID), 1);
    let (desired, observed, detached_at, _) = channel_state(&home, CHANNEL_ID);
    assert_eq!(desired, "stopped");
    assert_eq!(observed, "stopped");
    assert_eq!(detached_at, None);

    let started = raw_request(
        &home,
        "channel_start",
        json!({"channel": "pilot", "profile": "ops"}),
    );
    assert_eq!(started["ok"].as_bool(), Some(true), "{started}");
    assert_eq!(channel_state(&home, CHANNEL_ID).0, "running");

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_revoked_membership_survives_detach_and_blocks_reattach() {
    let home = home("revoked");
    let guard = start(&home);
    {
        let connection = open(&home);
        seed_profile(&connection);
        seed_channel(&connection, &home, true, "pilot");
        connection
            .execute(
                "UPDATE channels
                 SET observed_state = 'membership_revoked',
                     last_error = 'membership_revoked'
                 WHERE channel_id = ?1",
                rusqlite::params![CHANNEL_ID],
            )
            .expect("revoked membership");
    }
    let detached = raw_request(
        &home,
        "channel_detach",
        json!({"channel": "pilot", "profile": "ops"}),
    );
    assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
    let (_, observed, _, _) = channel_state(&home, CHANNEL_ID);
    assert_eq!(observed, "detached");
    let last_error: Option<String> = open(&home)
        .query_row(
            "SELECT last_error FROM channels WHERE channel_id = ?1",
            rusqlite::params![CHANNEL_ID],
            |row| row.get(0),
        )
        .expect("last error");
    assert_eq!(last_error.as_deref(), Some("membership_revoked"));

    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let refused = raw_request(
        &home,
        "channel_reattach",
        json!({
            "channel": "pilot",
            "profile": "ops",
            "root": workspace.to_str().expect("workspace"),
        }),
    );
    assert_eq!(refused["ok"].as_bool(), Some(false), "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("membership_revoked")
    );
    assert_eq!(count(&home, "bindings", CHANNEL_ID), 0);

    // It cannot be attached again, but its history can still be removed.
    seed_message(&open(&home), CHANNEL_ID, &Uuid::new_v4().to_string());
    let (.., detached_at, _) = channel_state(&home, CHANNEL_ID);
    let removed = raw_request(
        &home,
        "channel_detach",
        json!({"channel": "pilot", "profile": "ops", "remove_cache": true}),
    );
    assert_eq!(removed["ok"].as_bool(), Some(true), "{removed}");
    assert_eq!(removed["data"]["cache_cleared"].as_bool(), Some(true));
    assert_eq!(count(&home, "messages", CHANNEL_ID), 0);
    assert_eq!(channel_state(&home, CHANNEL_ID).2, detached_at);

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

/// LC58B-001: the event of an archive is behind the cursor and does not come
/// again, so what is known about it must survive a detach.
#[test]
fn an_archived_channel_is_still_archived_after_a_reattach() {
    for (error, after) in [
        (None, "archived"),
        // The server went back to a backup since, which may not know it.
        (Some("server_regression"), "stopped"),
    ] {
        let home = home("archived");
        let guard = start(&home);
        {
            let connection = open(&home);
            seed_profile(&connection);
            seed_channel(&connection, &home, true, "pilot");
            connection
                .execute(
                    "UPDATE channels SET desired_state = 'stopped',
                         observed_state = 'archived', last_error = ?2
                     WHERE channel_id = ?1",
                    rusqlite::params![CHANNEL_ID, error],
                )
                .expect("archived");
        }
        let detach = |more: Value| {
            let mut fields = json!({"channel": "pilot", "profile": "ops"});
            fields
                .as_object_mut()
                .expect("fields")
                .extend(more.as_object().expect("more").clone());
            let detached = raw_request(&home, "channel_detach", fields);
            assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
            assert_eq!(channel_state(&home, CHANNEL_ID).1, "detached");
        };
        detach(json!({}));
        // Removing the history afterwards does not forget it either.
        detach(json!({"remove_cache": true}));
        let workspace = home.join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        let attached = raw_request(
            &home,
            "channel_reattach",
            json!({
                "channel": "pilot",
                "profile": "ops",
                "root": workspace.to_str().expect("workspace"),
            }),
        );
        assert_eq!(attached["ok"].as_bool(), Some(true), "{attached}");
        assert_eq!(channel_state(&home, CHANNEL_ID).1, after, "{error:?}");
        let left: Option<String> = open(&home)
            .query_row(
                "SELECT last_error FROM channels WHERE channel_id = ?1",
                rusqlite::params![CHANNEL_ID],
                |row| row.get(0),
            )
            .expect("last error");
        assert_eq!(left, None, "{error:?}");
        stop(&home, guard);
        let _ = fs::remove_dir_all(&home);
    }
}

/// A channel that was deleted for everybody stays deleted here, whatever is done
/// to its rest.
#[test]
fn a_purged_channel_stays_purged_after_a_detach_and_a_stop() {
    let home = home("purged");
    let guard = start(&home);
    {
        let connection = open(&home);
        seed_profile(&connection);
        seed_channel(&connection, &home, true, "pilot");
        connection
            .execute(
                "UPDATE channels SET observed_state = 'purged', last_error = 'channel_purged'
                 WHERE channel_id = ?1",
                rusqlite::params![CHANNEL_ID],
            )
            .expect("purged");
    }
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let folder = workspace.to_str().expect("workspace");
    for (action, refusal) in [
        ("channel_detach", None),
        ("channel_stop", None),
        ("channel_reattach", Some("channel_purged")),
    ] {
        let mut request = json!({"channel": "pilot", "profile": "ops"});
        if action == "channel_reattach" {
            request["root"] = folder.into();
        }
        let answer = raw_request(&home, action, request);
        assert_eq!(answer["error"]["code"].as_str(), refusal, "{answer}");
        assert_eq!(channel_state(&home, CHANNEL_ID).1, "purged", "{action}");
        let reason: Option<String> = open(&home)
            .query_row("SELECT last_error FROM channels", [], |row| row.get(0))
            .expect("reason");
        assert_eq!(reason.as_deref(), Some("channel_purged"), "{action}");
    }

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn local_channels_and_already_detached_channels_fail_closed() {
    let home = home("local");
    let guard = start(&home);
    let local_id = {
        let connection = open(&home);
        seed_profile(&connection);
        seed_channel(&connection, &home, false, "local-only")
    };
    let local = raw_request(
        &home,
        "channel_detach",
        json!({"channel": "local-only", "profile": "ops"}),
    );
    assert_eq!(local["ok"].as_bool(), Some(false), "{local}");
    assert_eq!(local["error"]["code"].as_str(), Some("unsupported"));
    assert_eq!(count(&home, "bindings", &local_id), 0);

    let remote_id = {
        let connection = open(&home);
        seed_channel(&connection, &home, true, "pilot")
    };
    let detached = raw_request(
        &home,
        "channel_detach",
        json!({"channel": "pilot", "profile": "ops"}),
    );
    assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
    let again = raw_request(
        &home,
        "channel_detach",
        json!({"channel": "pilot", "profile": "ops"}),
    );
    assert_eq!(again["error"]["code"].as_str(), Some("channel_detached"));
    let bound = raw_request(
        &home,
        "bind",
        json!({"path": home, "channel": "pilot", "profile": "ops", "agent": "infra"}),
    );
    assert_eq!(bound["error"]["code"].as_str(), Some("channel_detached"));
    let not_detached = raw_request(
        &home,
        "channel_reattach",
        json!({"channel": "local-only", "profile": "ops"}),
    );
    assert_eq!(not_detached["error"]["code"].as_str(), Some("unsupported"));
    assert_eq!(count(&home, "bindings", &remote_id), 0);

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

/// F-039's detach cleanup against the real `postquay serve` binary. The test
/// runs only inside a disposable Secret Service on Linux; macOS and Windows
/// native acceptance is deferred to F-065.
#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use std::io::Write;
    use std::process::Stdio;
    use support::server::{
        TestServer, get, invite, invite_link, post, private_tempdir, wait_until_ready,
    };

    const ENV_MARKER: &str = "POSTQUAY_F039_DETACH_MARKER";
    const TEST_NAME: &str = "acceptance::detach_releases_a_held_claim_and_succeeds_offline";
    const ORG: &str = "88888888-8888-4888-8888-888888888888";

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

    fn enter_disposable() -> bool {
        if std::env::var_os(ENV_MARKER).is_some() {
            return true;
        }
        if !tools_available() {
            crate::support::skip::no_secret_service();
            return false;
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
            "the disposable Secret Service detach flow failed"
        );
        false
    }

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).expect("create directory");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
    }

    fn write_config(directory: &Path, listen: &str) -> PathBuf {
        let config = directory.join("server.toml");
        let text = format!(
            "[server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
             [auth]\n\
             access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
             [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
             admin = \"synthetic-subject\"\n",
            directory.display(),
        );
        fs::write(&config, text).expect("write server config");
        config
    }

    fn start_keyring() {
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
        assert!(
            keyring.wait().expect("wait for keyring").success(),
            "gnome-keyring-daemon failed"
        );
        sleep(Duration::from_millis(500));
    }

    fn admin_token(server: &TestServer) -> String {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, "synthetic-subject", ORG),
                "device": {"hostname_label": "synthetic-admin", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "admin exchange failed: {body}");
        body["access_token"]
            .as_str()
            .expect("admin token")
            .to_owned()
    }

    fn exchange(server: &TestServer) -> Value {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, "subject-b", ORG),
                "device": {"hostname_label": "host-b", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "exchange failed: {body}");
        body
    }

    fn add_member(server: &TestServer, admin: &str) {
        let (status, body) = post(
            server.address,
            "/v1/admin/members",
            &json!({
                "role": "member",
                "kind": "human",
                "name": "subject-b",
            }),
            Some(admin),
        );
        assert_eq!(status, 201, "add member failed: {body}");
    }

    fn invite_and_redeem(
        server: &TestServer,
        admin: &str,
        b_token: &str,
        b_account: &str,
        channel_id: &str,
    ) -> String {
        let (status, invitation) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/invitations"),
            &json!({"intended_account_id": b_account, "agent_name": "builder"}),
            Some(admin),
        );
        assert_eq!(status, 201, "invitation failed: {invitation}");
        let invite = invitation["invite"].as_str().expect("invite");
        let rest = invite.strip_prefix("postquay://").expect("invite scheme");
        let (_origin, rest) = rest.split_once("/join/").expect("join path");
        let (invite_id, secret) = rest.split_once('#').expect("invite id and secret");
        let (status, redeemed) = post(
            server.address,
            "/v1/invitations/redeem",
            &json!({"invite_id": invite_id, "secret": secret}),
            Some(b_token),
        );
        assert_eq!(status, 200, "redeem failed: {redeemed}");
        redeemed["agent_id"].as_str().expect("b agent").to_owned()
    }

    fn create_session(
        server: &TestServer,
        token: &str,
        channel_id: &str,
        agent_id: &str,
    ) -> String {
        let (status, session) = post(
            server.address,
            "/v1/sessions",
            &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
            Some(token),
        );
        assert_eq!(status, 201, "session failed: {session}");
        session["session_id"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    fn generation(server: &TestServer, token: &str, channel_id: &str) -> i64 {
        let (status, detail) = get(
            server.address,
            &format!("/v1/channels/{channel_id}"),
            Some(token),
        );
        assert_eq!(status, 200, "channel detail failed: {detail}");
        detail["generation"].as_i64().expect("generation")
    }

    fn publish(
        server: &TestServer,
        token: &str,
        channel_id: &str,
        session_id: &str,
        generation: i64,
    ) -> String {
        let message_id = Uuid::new_v4().to_string();
        let (status, published) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/messages"),
            &json!({
                "message_id": message_id,
                "operation_id": Uuid::new_v4().to_string(),
                "generation": generation,
                "session_id": session_id,
                "kind": "question",
                "recipient": "infra",
                "subject": "deploy",
                "body": "Synthetic detach claim exercise.",
            }),
            Some(token),
        );
        assert_eq!(status, 201, "publish failed: {published}");
        message_id
    }

    fn inbox_count(home: &Path) -> i64 {
        open(home)
            .query_row(
                "SELECT count(*) FROM messages m JOIN channels c ON c.channel_id = m.channel_id
                 WHERE c.name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("inbox count")
    }

    fn lease_state(home: &Path, lease_id: &str) -> String {
        open(home)
            .query_row(
                "SELECT state FROM claim_leases WHERE lease_id = ?1",
                rusqlite::params![lease_id],
                |row| row.get(0),
            )
            .expect("lease state")
    }

    fn wait_until(limit: Duration, what: &str, mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + limit;
        loop {
            if predicate() {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            sleep(Duration::from_millis(25));
        }
    }

    fn bind(home: &Path, path: &Path, channel: &str, agent: &str) -> String {
        let output = run(
            home,
            &[
                "bind",
                path.to_str().expect("workspace"),
                "--channel",
                channel,
                "--agent",
                agent,
            ],
        );
        let value = envelope(&output);
        assert!(output.status.success(), "bind failed: {value}");
        value["data"]["binding"]
            .as_str()
            .expect("binding")
            .to_owned()
    }

    fn session_run_stdin(
        home: &Path,
        cwd: &Path,
        binding: &str,
        args: &[&str],
        input: &[u8],
    ) -> Output {
        let mut command = command(home);
        command
            .current_dir(cwd)
            .args(["session", "launch", "--binding", binding, "--"])
            .arg(env!("CARGO_BIN_EXE_postquay"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn session command");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input)
            .or_else(|error| match error.kind() {
                // The command refused its arguments without reading its input.
                std::io::ErrorKind::BrokenPipe => Ok(()),
                _ => Err(error),
            })
            .expect("write stdin");
        child.wait_with_output().expect("wait for session command")
    }

    #[test]
    fn detach_releases_a_held_claim_and_succeeds_offline() {
        if !enter_disposable() {
            return;
        }
        start_keyring();
        let server_dir = private_tempdir();
        let config = write_config(server_dir.path(), "127.0.0.1:0");
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let origin = server.pin_origin(&config);

        let state = home("acceptance");
        let guard = start(&state);
        let login = run(
            &state,
            &[
                "connect",
                &invite_link(&origin, "synthetic-subject"),
                "--profile",
                "eng",
                "--yes",
                "--json",
            ],
        );
        let login_value = envelope(&login);
        assert!(
            login.status.success(),
            "login failed: {login_value} stderr={}",
            String::from_utf8_lossy(&login.stderr)
        );
        let channel = ok(
            &state,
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
        let infra_agent_id = channel["data"]["agent_id"]
            .as_str()
            .expect("infra agent id")
            .to_owned();

        let admin = admin_token(&server);
        add_member(&server, &admin);
        let b = exchange(&server);
        let b_token = b["access_token"].as_str().expect("b token").to_owned();
        let b_account = b["account"]["account_id"]
            .as_str()
            .expect("b account")
            .to_owned();
        let b_agent = invite_and_redeem(&server, &admin, &b_token, &b_account, &remote_channel_id);
        let channel_generation = generation(&server, &b_token, &remote_channel_id);
        let b_session = create_session(&server, &b_token, &remote_channel_id, &b_agent);
        let message_id = publish(
            &server,
            &b_token,
            &remote_channel_id,
            &b_session,
            channel_generation,
        );

        ok(&state, &["channel", "start", "remote", "--profile", "eng"]);
        wait_until(Duration::from_secs(20), "one inbox row", || {
            inbox_count(&state) == 1
        });
        let workspace = private_tempdir();
        let binding = bind(&state, workspace.path(), "remote", "infra");
        let claimed = envelope(&session_run_stdin(
            &state,
            workspace.path(),
            &binding,
            &["agent", "claim", &message_id, "--json"],
            &json!({"operation_id": Uuid::new_v4().to_string()})
                .to_string()
                .into_bytes(),
        ));
        assert_eq!(claimed["ok"].as_bool(), Some(true), "{claimed}");
        assert_eq!(
            claimed["data"]["holder_agent_id"].as_str(),
            Some(infra_agent_id.as_str())
        );
        let lease_id = claimed["data"]["lease_id"]
            .as_str()
            .expect("lease id")
            .to_owned();
        assert_eq!(lease_state(&state, &lease_id), "active");

        // Detach while the profile is signed in and the channel is running: the
        // reply is local and the daemon releases the claim and ends the session
        // in the background, exactly like `channel stop` (F-039).
        let detached = raw_request(
            &state,
            "channel_detach",
            json!({"channel": "remote", "profile": "eng"}),
        );
        assert_eq!(detached["ok"].as_bool(), Some(true), "{detached}");
        assert_eq!(
            detached["data"]["remote_channel_id"].as_str(),
            Some(remote_channel_id.as_str())
        );
        let bindings: i64 = open(&state)
            .query_row(
                "SELECT count(*) FROM bindings b JOIN channels c ON c.channel_id = b.channel_id
                 WHERE c.name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("binding count");
        assert_eq!(bindings, 0);
        wait_until(Duration::from_secs(20), "released claim", || {
            lease_state(&state, &lease_id) == "released"
        });
        let (desired, observed, detached_at): (String, String, Option<String>) = open(&state)
            .query_row(
                "SELECT desired_state, observed_state, detached_at
                 FROM channels WHERE name = 'remote' AND profile_id IS NOT NULL",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("channel state");
        assert_eq!(desired, "stopped");
        assert_eq!(observed, "detached");
        assert!(detached_at.is_some());
        assert_eq!(
            generation(&server, &b_token, &remote_channel_id),
            channel_generation,
            "detach never changes the server generation"
        );

        // A second running channel detaches offline: the local reply never waits
        // for the worker or the network.
        let second = ok(
            &state,
            &[
                "channel",
                "create",
                "remote-two",
                "--profile",
                "eng",
                "--agent",
                "ops",
            ],
        );
        assert!(second["data"]["remote_channel_id"].as_str().is_some());
        ok(
            &state,
            &["channel", "start", "remote-two", "--profile", "eng"],
        );
        let _ = server.stop_gracefully();
        let started = Instant::now();
        let offline = raw_request(
            &state,
            "channel_detach",
            json!({"channel": "remote-two", "profile": "eng"}),
        );
        let elapsed = started.elapsed();
        assert_eq!(offline["ok"].as_bool(), Some(true), "{offline}");
        assert!(
            elapsed < Duration::from_secs(3),
            "an offline detach must answer immediately, took {elapsed:?}"
        );
        let (_, observed_two, detached_two): (String, String, Option<String>) = open(&state)
            .query_row(
                "SELECT desired_state, observed_state, detached_at
                 FROM channels WHERE name = 'remote-two' AND profile_id IS NOT NULL",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("second channel state");
        assert_eq!(observed_two, "detached");
        assert!(detached_two.is_some());

        stop(&state, guard);
        let _ = fs::remove_dir_all(&state);
    }
}
