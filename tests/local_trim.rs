//! F-045 local cache trimming acceptance through the real `postquay service`
//! binary. The journal is seeded directly with a synthetic signed-out profile
//! and a remote channel, so the service asks no keychain and the local commands
//! run without any server.
//!
//! Every state directory, cache file, message and attachment is disposable and
//! synthetic. No credential, identity provider, channel or live server is
//! contacted. Native macOS and Windows acceptance is deferred to F-065.

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

const PROFILE_ID: &str = "00000000-0000-4000-8000-0000000000f1";
const DEVICE_ID: &str = "00000000-0000-4000-8000-0000000000d1";
const CHANNEL_ID: &str = "00000000-0000-4000-8000-0000000000c1";
const AGENT_ID: &str = "00000000-0000-4000-8000-0000000000a1";
const QUESTION_ID: &str = "00000000-0000-4000-8000-0000000000e1";
const ANSWER_ID: &str = "00000000-0000-4000-8000-0000000000e2";
const RESOLUTION_ID: &str = "00000000-0000-4000-8000-0000000000e3";

fn home_dir() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let path = scratch::dir(format!("pq-local-trim-{}-{}", std::process::id(), &id[..8]));
    fs::create_dir_all(&path).expect("state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    path
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        .output()
        .expect("run postquay")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

struct ServiceGuard(Child);

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn start(home: &Path) -> ServiceGuard {
    ServiceGuard(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "start"])
            .env("POSTQUAY_HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service"),
    )
}

fn wait_ready(home: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run(home, &["service", "status"]);
        if envelope(&output)["data"]["state"].as_str() == Some("running") {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready");
        }
        sleep(Duration::from_millis(25));
    }
}

fn stop(home: &Path, mut guard: ServiceGuard) {
    assert!(run(home, &["service", "stop"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if guard.0.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = guard.0.kill();
            panic!("service did not exit");
        }
        sleep(Duration::from_millis(25));
    }
}

fn migrate(home: &Path) {
    let guard = start(home);
    wait_ready(home);
    stop(home, guard);
}

fn open(database: &Path) -> rusqlite::Connection {
    open_db(database)
}

fn cache_file(home: &Path, message_id: &str) -> PathBuf {
    home.join("cache")
        .join("attachments")
        .join(CHANNEL_ID)
        .join(message_id)
        .join("1")
}

#[derive(Default)]
struct Seed {
    local: bool,
    purged: bool,
    revoked: bool,
    evicted: bool,
}

fn seed(database: &Path, home: &Path, options: Seed) {
    let connection = open(database);
    let timestamp = "2020-01-01T00:00:00Z";
    let remote_channel_id = if options.local {
        None
    } else {
        Some("remote-channel")
    };
    let observed = if options.revoked {
        "membership_revoked"
    } else {
        "connected"
    };
    let last_error = if options.purged {
        Some("channel_purged")
    } else {
        None
    };
    connection
        .execute(
            "INSERT INTO profiles
             (profile_id, name, origin, account_id, device_id, credential_ref,
              desired_state, observed_state, created_at, updated_at)
             VALUES (?1, 'ops', 'https://comms.example.test', ?2, ?3,
                     'postquay/synthetic', 'signed_out', 'signed_out', ?4, ?4)",
            rusqlite::params![
                PROFILE_ID,
                "00000000-0000-4000-8000-0000000000e9",
                DEVICE_ID,
                timestamp
            ],
        )
        .expect("profile");
    connection
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state, last_error,
              created_at, updated_at, profile_id, remote_channel_id)
             VALUES (?1, 1, 'pilot', 'running', ?2, ?3, ?4, ?4, ?5, ?6)",
            rusqlite::params![
                CHANNEL_ID,
                observed,
                last_error,
                timestamp,
                if options.local {
                    None
                } else {
                    Some(PROFILE_ID)
                },
                remote_channel_id
            ],
        )
        .expect("channel");
    connection
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, 'infra', ?2)",
            rusqlite::params![AGENT_ID, timestamp],
        )
        .expect("agent");
    connection
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES (?1, ?2, 'infra', ?3, 1, 'remote_self')",
            rusqlite::params![CHANNEL_ID, AGENT_ID, timestamp],
        )
        .expect("membership");

    let messages = [
        (
            1i64,
            QUESTION_ID,
            "question",
            None,
            true,
            "synthetic question",
        ),
        (
            2,
            ANSWER_ID,
            "answer",
            Some(QUESTION_ID),
            false,
            "synthetic answer",
        ),
        (
            3,
            RESOLUTION_ID,
            "resolution",
            Some(QUESTION_ID),
            false,
            "synthetic resolution",
        ),
    ];
    for (sequence, message_id, kind, parent, requires_response, body) in messages {
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                rusqlite::params![
                    CHANNEL_ID,
                    sequence,
                    Uuid::new_v4().to_string(),
                    AGENT_ID,
                    timestamp,
                    serde_json::json!({"message_id": message_id}).to_string()
                ],
            )
            .expect("event");
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'subject', ?8, ?9)",
                rusqlite::params![
                    CHANNEL_ID,
                    message_id,
                    QUESTION_ID,
                    parent,
                    AGENT_ID,
                    kind,
                    if requires_response { 1 } else { 0 },
                    body,
                    timestamp
                ],
            )
            .expect("message");
    }
    let cache = cache_file(home, QUESTION_ID);
    fs::create_dir_all(cache.parent().expect("cache parent")).expect("cache dir");
    fs::write(&cache, b"cached attachment").expect("cache file");
    connection
        .execute(
            "INSERT INTO message_attachments
             (channel_id, message_id, attachment_index, origin, name, size_bytes,
              sha256, blob_id, cache_path, verification_state, created_at)
             VALUES (?1, ?2, 1, 'remote', 'evidence.bin', 17, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                CHANNEL_ID,
                QUESTION_ID,
                "a".repeat(64),
                Uuid::new_v4().to_string(),
                cache.to_string_lossy(),
                "verified",
                timestamp
            ],
        )
        .expect("attachment");
    if options.evicted {
        connection
            .execute(
                "UPDATE messages
                 SET subject = '', body = '', manifest_digest = NULL,
                     evicted_at = ?2, eviction_reason = 'local_trim'
                 WHERE channel_id = ?1 AND thread_id = ?3",
                rusqlite::params![CHANNEL_ID, timestamp, QUESTION_ID],
            )
            .expect("evicted");
        connection
            .execute(
                "DELETE FROM message_attachments WHERE channel_id = ?1",
                rusqlite::params![CHANNEL_ID],
            )
            .expect("attachments");
        connection
            .execute(
                "INSERT INTO local_trims
                 (trim_id, channel_id, scope, trigger, cutoff, high_water_seq,
                  generation, state, counts_json, error_class, created_at,
                  updated_at, completed_at)
                 VALUES (?1, ?2, 'local', 'manual', '2030-01-01T00:00:00Z', 3, 1,
                         'rows_done', '{}', NULL, ?3, ?3, NULL)",
                rusqlite::params![Uuid::new_v4().to_string(), CHANNEL_ID, timestamp],
            )
            .expect("trim row");
    }
}

fn preview(home: &Path, attachments_only: bool) -> Value {
    let mut args = vec![
        "history",
        "preview",
        "--channel",
        "pilot",
        "--scope",
        "local",
        "--before",
        "2030-01-01T00:00:00Z",
    ];
    if attachments_only {
        args.push("--attachments-only");
    }
    args.push("--json");
    let output = run(home, &args);
    let value = envelope(&output);
    assert!(
        output.status.success(),
        "preview failed: {value} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    value
}

fn apply(home: &Path, preview_id: &str) -> Value {
    let output = run(
        home,
        &["history", "apply", "--preview", preview_id, "--json"],
    );
    let value = envelope(&output);
    assert!(
        output.status.success(),
        "apply failed: {value} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    value
}

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while path.exists() {
        assert!(Instant::now() < deadline, "file was not removed: {path:?}");
        sleep(Duration::from_millis(25));
    }
}

#[test]
fn trim_offline_and_restart_while_another_device_keeps_its_history() {
    let home = home_dir();
    let database = home.join("journal.sqlite");
    migrate(&home);
    seed(&database, &home, Seed::default());

    let guard = start(&home);
    wait_ready(&home);
    let preview_value = preview(&home, false);
    let data = &preview_value["data"];
    assert_eq!(data["scope"].as_str(), Some("local"));
    assert_eq!(data["channel"].as_str(), Some("pilot"));
    assert_eq!(data["counts"]["threads"].as_i64(), Some(1));
    assert_eq!(data["counts"]["messages"].as_i64(), Some(3));
    assert_eq!(data["counts"]["attachments"].as_i64(), Some(1));
    assert_eq!(data["counts"]["bytes"].as_u64(), Some(17));
    assert_eq!(data["empty"].as_bool(), Some(false));
    assert!(data["reasons"]["open"].as_i64().unwrap_or(0) == 0);
    let preview_id = data["preview_id"].as_str().expect("preview id").to_owned();

    let applied = apply(&home, &preview_id);
    let applied = &applied["data"];
    assert_eq!(applied["state"].as_str(), Some("completed"));
    assert_eq!(applied["counts"]["threads"].as_i64(), Some(1));
    assert_eq!(applied["counts"]["messages"].as_i64(), Some(3));
    assert_eq!(applied["counts"]["attachments"].as_i64(), Some(1));
    assert_eq!(applied["counts"]["files"].as_i64(), Some(1));
    assert_eq!(applied["counts"]["bytes"].as_u64(), Some(17));
    assert_eq!(applied["cache_bytes_remaining"].as_u64(), Some(0));
    assert!(applied["sqlite_free_pages"].as_i64().is_some());
    assert!(applied["wal_bytes"].as_i64().is_some());
    // The envelope never carries content or a path.
    let text = serde_json::to_string(&applied).expect("json");
    assert!(!text.contains("synthetic question"), "{text}");
    assert!(!text.contains("evidence.bin"), "{text}");
    assert!(!text.contains("/cache/"), "{text}");
    wait_for_file(&cache_file(&home, QUESTION_ID));

    // A restart keeps the content-free placeholders, does not re-download the
    // evicted body and runs the startup sweep without resurrecting the file.
    stop(&home, guard);
    // A trim that was cut off is ended, so it does not keep its channel closed.
    open(&database)
        .execute(
            "INSERT INTO local_trims
             (trim_id, channel_id, scope, trigger, cutoff, high_water_seq, generation,
              state, counts_json, error_class, created_at, updated_at, completed_at)
             VALUES ('00000000-0000-4000-8000-0000000000f7', ?1, 'local', 'manual', '2030-01-01T00:00:00Z', 3, 1,
                     'rows_done', '{}', NULL, '2026-01-01T00:00:00Z',
                     '2026-01-01T00:00:00Z', NULL)",
            rusqlite::params![CHANNEL_ID],
        )
        .expect("interrupted trim");
    let guard = start(&home);
    wait_ready(&home);
    assert!(!cache_file(&home, QUESTION_ID).exists());
    let ended: String = open(&database)
        .query_row(
            "SELECT state || ' ' || error_class FROM local_trims WHERE trim_id = '00000000-0000-4000-8000-0000000000f7'",
            [],
            |row| row.get(0),
        )
        .expect("interrupted trim");
    assert_eq!(ended, "failed interrupted");
    {
        let connection = open(&database);
        let cleared: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages
                 WHERE channel_id = ?1 AND body = '' AND subject = ''
                   AND evicted_at IS NOT NULL AND eviction_reason = 'local_trim'",
                rusqlite::params![CHANNEL_ID],
                |row| row.get(0),
            )
            .expect("cleared");
        assert_eq!(cleared, 3, "every eligible message stays a placeholder");
        let attachments: i64 = connection
            .query_row(
                "SELECT count(*) FROM message_attachments WHERE channel_id = ?1",
                rusqlite::params![CHANNEL_ID],
                |row| row.get(0),
            )
            .expect("attachments");
        assert_eq!(attachments, 0);
        let state: String = connection
            .query_row(
                "SELECT state FROM local_trims
                 WHERE channel_id = ?1 AND error_class IS NULL",
                rusqlite::params![CHANNEL_ID],
                |row| row.get(0),
            )
            .expect("trim state");
        assert_eq!(state, "completed");
    }
    {
        let connection = open(&database);
        let events: i64 = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                rusqlite::params![CHANNEL_ID],
                |row| row.get(0),
            )
            .expect("events");
        assert_eq!(events, 3, "events, IDs and thread links stay");
    }
    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_due_local_policy_prepares_and_cleans_up_after_service_start() {
    let home = home_dir();
    let database = home.join("journal.sqlite");
    migrate(&home);
    seed(&database, &home, Seed::default());
    let cache = cache_file(&home, QUESTION_ID);
    assert!(cache.exists());
    let guard = start(&home);
    wait_ready(&home);
    let changed = run(
        &home,
        &[
            "history",
            "policy",
            "--channel",
            "pilot",
            "--scope",
            "local",
            "--enable",
            "--interval",
            "daily",
            "--json",
        ],
    );
    let policy = envelope(&changed);
    assert!(changed.status.success(), "{policy}");
    assert_eq!(policy["data"]["enabled"], true);
    assert_eq!(policy["data"]["estimate"]["empty"], false);
    stop(&home, guard);
    open(&database).execute(
        "UPDATE retention_policies SET next_due_at = '2020-01-01T00:00:00Z' WHERE channel_id = ?1",
        [CHANNEL_ID],
    ).unwrap();

    let guard = start(&home);
    wait_ready(&home);
    wait_for_file(&cache);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = run(
            &home,
            &[
                "history",
                "policy",
                "status",
                "--channel",
                "pilot",
                "--json",
            ],
        );
        let policy = envelope(&status);
        assert!(status.status.success(), "{policy}");
        if policy["data"]["last_outcome"] == "completed" {
            assert_eq!(policy["data"]["estimate"]["empty"], true);
            assert_eq!(policy["data"]["last_report"]["files"], 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "scheduled policy did not settle: {policy}"
        );
        sleep(Duration::from_millis(25));
    }
    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_restart_sweeps_files_left_after_rows_done() {
    let home = home_dir();
    let database = home.join("journal.sqlite");
    migrate(&home);
    seed(
        &database,
        &home,
        Seed {
            evicted: true,
            ..Seed::default()
        },
    );
    // The evicted message row is missing (seed deletes the attachment row), so
    // the cache file is unreferenced and the startup sweep removes it.
    let cache = cache_file(&home, QUESTION_ID);
    assert!(cache.exists());
    let guard = start(&home);
    wait_ready(&home);
    wait_for_file(&cache);
    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn attachment_only_eviction_resets_the_row_and_keeps_the_message() {
    let home = home_dir();
    let database = home.join("journal.sqlite");
    migrate(&home);
    seed(&database, &home, Seed::default());
    let guard = start(&home);
    wait_ready(&home);
    let preview_value = preview(&home, true);
    assert_eq!(
        preview_value["data"]["counts"]["attachments"].as_i64(),
        Some(1)
    );
    assert_eq!(
        preview_value["data"]["attachments_only"].as_bool(),
        Some(true)
    );
    let preview_id = preview_value["data"]["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    assert_eq!(
        open(&database).execute(
            "UPDATE message_attachments SET sha256 = ?3 WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![CHANNEL_ID, QUESTION_ID, "b".repeat(64)],
        ).expect("replace the recorded attachment after preview"),
        1,
    );
    let refused = run(
        &home,
        &["history", "apply", "--preview", &preview_id, "--json"],
    );
    assert_eq!(refused.status.code(), Some(6), "{refused:?}");
    assert_eq!(envelope(&refused)["error"]["code"], "stale_preview");
    assert!(cache_file(&home, QUESTION_ID).is_file());

    let refreshed = preview(&home, true);
    let applied = apply(&home, refreshed["data"]["preview_id"].as_str().unwrap());
    assert_eq!(applied["data"]["counts"]["messages"].as_i64(), Some(0));
    assert_eq!(applied["data"]["counts"]["attachments"].as_i64(), Some(1));
    wait_for_file(&cache_file(&home, QUESTION_ID));
    {
        let connection = open(&database);
        let (body, evicted, state, cache): (String, Option<String>, String, Option<String>) =
            connection
                .query_row(
                    "SELECT m.body, m.evicted_at, a.verification_state, a.cache_path
                 FROM messages m JOIN message_attachments a
                   ON a.channel_id = m.channel_id AND a.message_id = m.message_id
                 WHERE m.message_id = ?1",
                    rusqlite::params![QUESTION_ID],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("row");
        assert_eq!(body, "synthetic question", "the message stays readable");
        assert_eq!(evicted, None);
        assert_eq!(state, "remote");
        assert_eq!(cache, None);
    }
    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_local_channel_is_unsupported_and_purged_or_revoked_channels_are_refused() {
    for (options, expected, exit) in [
        (
            Seed {
                local: true,
                ..Seed::default()
            },
            "unsupported",
            2,
        ),
        (
            Seed {
                purged: true,
                ..Seed::default()
            },
            "channel_purged",
            3,
        ),
        (
            Seed {
                revoked: true,
                ..Seed::default()
            },
            "membership_revoked",
            5,
        ),
    ] {
        let home = home_dir();
        let database = home.join("journal.sqlite");
        migrate(&home);
        seed(&database, &home, options);
        let guard = start(&home);
        wait_ready(&home);
        let output = run(
            &home,
            &[
                "history",
                "preview",
                "--channel",
                "pilot",
                "--scope",
                "local",
                "--before",
                "2030-01-01T00:00:00Z",
                "--json",
            ],
        );
        assert_eq!(output.status.code(), Some(exit), "{output:?}");
        let value = envelope(&output);
        assert_eq!(value["ok"].as_bool(), Some(false), "{value}");
        assert_eq!(value["error"]["code"].as_str(), Some(expected), "{value}");
        stop(&home, guard);
        let _ = fs::remove_dir_all(&home);
    }
}

#[test]
fn a_changed_or_used_preview_is_refused_and_writes_nothing() {
    let home = home_dir();
    let database = home.join("journal.sqlite");
    migrate(&home);
    seed(&database, &home, Seed::default());
    let guard = start(&home);
    wait_ready(&home);
    let raw = run(
        &home,
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "local",
            "--before",
            "2030-01-01T00:00:00Z",
            "--json",
        ],
    );
    let preview_value = envelope(&raw);
    assert!(raw.status.success(), "preview failed: {preview_value}");
    let preview_id = preview_value["data"]["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    // Change the eligibility decision after the preview: an active claim on
    // the thread is a local barrier, so the recomputed eligible set differs.
    {
        let connection = open(&database);
        connection
            .execute(
                "INSERT INTO claim_leases
                 (lease_id, channel_id, message_id, fencing, agent_id, session_id,
                  device_id, state, expires_at, created_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, 'active',
                         '2030-01-01T00:00:00Z', ?7)",
                rusqlite::params![
                    Uuid::new_v4().to_string(),
                    CHANNEL_ID,
                    QUESTION_ID,
                    AGENT_ID,
                    Uuid::new_v4().to_string(),
                    DEVICE_ID,
                    "2026-01-01T00:00:00Z"
                ],
            )
            .expect("claim");
    }
    let output = run(
        &home,
        &["history", "apply", "--preview", &preview_id, "--json"],
    );
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    let refused = envelope(&output);
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("changed"),
        "{refused}"
    );
    let connection = open(&database);
    let bodies: i64 = connection
        .query_row(
            "SELECT count(*) FROM messages WHERE channel_id = ?1 AND body <> ''",
            rusqlite::params![CHANNEL_ID],
            |row| row.get(0),
        )
        .expect("bodies");
    assert_eq!(bodies, 3, "a refused apply writes nothing");
    // Remove the barrier so eligibility matches again: the already-attempted
    // preview ticket is still refused, and a succeeded preview cannot be reused.
    connection
        .execute(
            "DELETE FROM claim_leases WHERE channel_id = ?1",
            [CHANNEL_ID],
        )
        .expect("clear claim");
    drop(connection);
    let output = run(
        &home,
        &["history", "apply", "--preview", &preview_id, "--json"],
    );
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("stale_preview")
    );
    // Now take a fresh preview, apply it successfully, and prove re-applying
    // that succeeded preview ticket is also refused as stale_preview.
    let fresh_raw = run(
        &home,
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "local",
            "--before",
            "2030-01-01T00:00:00Z",
            "--json",
        ],
    );
    assert!(fresh_raw.status.success(), "{fresh_raw:?}");
    let fresh_id = envelope(&fresh_raw)["data"]["preview_id"]
        .as_str()
        .expect("fresh preview id")
        .to_owned();
    let applied = run(
        &home,
        &["history", "apply", "--preview", &fresh_id, "--json"],
    );
    assert!(applied.status.success(), "{applied:?}");
    let replayed = run(
        &home,
        &["history", "apply", "--preview", &fresh_id, "--json"],
    );
    assert_eq!(replayed.status.code(), Some(6), "{replayed:?}");
    assert_eq!(
        envelope(&replayed)["error"]["code"].as_str(),
        Some("stale_preview")
    );
    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

/// F-056: a thread retired by a completed local trim stays an empty placeholder
/// when a later legacy import (or a repeat delta import) sees the same message
/// again. The import honours the retirement, writes no body and reports it.
#[test]
fn a_retired_thread_is_honoured_by_a_repeat_legacy_import() {
    use sha2::{Digest, Sha256};

    fn hex_sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn manifest_digest(files: &[(String, u64, String)]) -> String {
        let mut hasher = Sha256::new();
        let mut first = true;
        for (offset, (name, size, sha)) in files.iter().enumerate() {
            for field in [
                (offset + 1).to_string(),
                name.clone(),
                size.to_string(),
                sha.clone(),
            ] {
                if !first {
                    hasher.update([0]);
                }
                hasher.update(field.as_bytes());
                first = false;
            }
        }
        format!("{:x}", hasher.finalize())
    }

    let home = home_dir();
    let database = home.join("journal.sqlite");
    migrate(&home);
    seed(
        &database,
        &home,
        Seed {
            local: true,
            ..Seed::default()
        },
    );

    // Simulate the durable effect of a completed local trim: the root is an
    // evicted placeholder with no body or subject.
    {
        let connection = open(&database);
        connection
            .execute(
                "UPDATE messages
                 SET body = '', subject = '', evicted_at = '2026-02-01T00:00:00Z',
                     eviction_reason = 'local_trim'
                 WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![CHANNEL_ID, QUESTION_ID],
            )
            .expect("evict");
    }

    // A synthetic one-message share containing the retired root.
    let share = home.join("synthetic-share");
    fs::create_dir_all(share.join("OWNER")).expect("owner");
    fs::create_dir_all(share.join("INFRA")).expect("infra");
    fs::write(
        share.join("channel.json"),
        serde_json::json!({
            "protocol_version": 1,
            "channel_id": "99999999-9999-4999-8999-999999999999",
            "roles": ["OWNER", "INFRA"],
            "poll_interval_ms": 250,
            "created_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string(),
    )
    .expect("channel");
    let dir = share.join("OWNER").join(QUESTION_ID);
    fs::create_dir_all(&dir).expect("message dir");
    let body = b"synthetic retired body";
    fs::write(dir.join("body.txt"), body).expect("body");
    let message = serde_json::json!({
        "message_id": QUESTION_ID,
        "thread_id": QUESTION_ID,
        "parent_id": null,
        "sender_role": "OWNER",
        "recipient_role": "INFRA",
        "kind": "question",
        "subject": "synthetic retired subject",
        "requires_response": true,
        "created_at": "2026-01-02T03:00:00.000Z",
        "body_file": "body.txt",
    })
    .to_string();
    fs::write(dir.join("message.json"), &message).expect("message");
    let files = vec![
        (
            "message.json".to_owned(),
            message.len() as u64,
            hex_sha(message.as_bytes()),
        ),
        ("body.txt".to_owned(), body.len() as u64, hex_sha(body)),
    ];
    let manifest = serde_json::json!({
        "files": files
            .iter()
            .map(|(name, size, sha)| serde_json::json!({
                "name": name,
                "size_bytes": size,
                "sha256": sha,
            }))
            .collect::<Vec<_>>(),
        "manifest_digest": manifest_digest(&files),
    })
    .to_string();
    fs::write(dir.join("manifest.json"), manifest).expect("manifest");

    let guard = start(&home);
    wait_ready(&home);
    assert!(run(&home, &["channel", "stop", "pilot"]).status.success());
    let attached = run(
        &home,
        &[
            "legacy",
            "attach",
            "--share",
            share.to_str().expect("share path"),
            "--role",
            "OWNER",
            "--channel",
            "pilot",
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert_eq!(
        attached.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&attached.stdout)
    );

    for attempt in 0..2 {
        let imported = run(
            &home,
            &[
                "legacy",
                "import",
                "--share",
                share.to_str().expect("share path"),
                "--channel",
                "pilot",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--json",
            ],
        );
        assert_eq!(
            imported.status.code(),
            Some(0),
            "attempt {attempt}: {}",
            String::from_utf8_lossy(&imported.stdout)
        );
        let value = envelope(&imported);
        assert_eq!(value["data"]["inserted"].as_i64(), Some(0));
        assert_eq!(value["data"]["honoured_retirements"].as_i64(), Some(1));
        assert_eq!(value["data"]["complete"].as_bool(), Some(true));
    }
    {
        let connection = open(&database);
        let (body, evicted): (String, Option<String>) = connection
            .query_row(
                "SELECT body, evicted_at FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![CHANNEL_ID, QUESTION_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("placeholder");
        assert_eq!(body, "", "a retired placeholder stays empty");
        assert!(evicted.is_some());
    }
    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[allow(dead_code)]
fn open_db(path: impl AsRef<std::path::Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}
