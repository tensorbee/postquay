//! S07 exit demonstration, F-043 lifecycle CLI and terminal.
//!
//! One real `postquay serve` binary, one-use invites and two
//! disposable homes ("desk" and "laptop") joined to one channel. The laptop
//! queues a stale send, the desk archives, restores once and purges after the
//! deadline, and the returning laptop must never publish the stale send or
//! resurrect the channel. A pre-purge backup restored with the independent
//! deletions log serves none of the purged content, and a reused name gets a
//! fresh channel ID.
//!
//! Time passes only by editing a stopped server's SQLite fixture (S7-R11); no
//! production clock override exists. The test runs only inside a disposable
//! Secret Service on Linux; native macOS and Windows acceptance is deferred to
//! F-065. Synthetic accounts, one-use invites and disposable
//! databases only. No real identity provider, channel, backup or credential is
//! contacted.

#![cfg(target_os = "linux")]

mod support;
use support::agent::scratch;

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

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
    let output = crate::support::server::approved_run(|| run(home, args));
    let value = envelope(&output);
    assert!(
        output.status.success(),
        "{args:?} failed: {value} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    value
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
    let child = command(home)
        .args(["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service");
    let guard = ServiceGuard(child);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let value = envelope(&run(home, &["service", "status"]));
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

struct TempHome(PathBuf);

impl std::ops::Deref for TempHome {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn home(name: &str) -> TempHome {
    let id = Uuid::new_v4().to_string();
    let path = scratch::dir(format!(
        "pq-exit-s07-{name}-{}-{}",
        std::process::id(),
        &id[..8]
    ));
    private_dir(&path);
    TempHome(path)
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
}

fn open(home: &Path) -> rusqlite::Connection {
    support::server::open_db(home.join("journal.sqlite"))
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

fn created_set(output: &Output) -> PathBuf {
    let envelope = envelope(output);
    assert_eq!(envelope["ok"].as_bool(), Some(true), "{envelope}");
    PathBuf::from(
        envelope["data"]["set"]
            .as_str()
            .expect("set path in the envelope"),
    )
}

#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use support::server::{
        OrganisationSeed, TestServer, config_text, get, invite, invite_link, post, private_tempdir,
        wait_until_ready,
    };

    const ENV_MARKER: &str = "POSTQUAY_S07_EXIT_MARKER";
    const TEST_NAME: &str = "acceptance::archive_restore_and_purge_hold_the_returning_laptop";
    const ORG: &str = "55555555-5555-4555-8555-555555555556";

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
            "the disposable Secret Service S07 exit flow failed"
        );
        false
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

    fn login(home: &Path, origin: &str) -> Value {
        let output = run(
            home,
            &[
                "connect",
                &invite_link(origin, "synthetic-subject"),
                "--profile",
                "eng",
                "--yes",
                "--json",
            ],
        );
        let value = envelope(&output);
        assert!(
            output.status.success(),
            "login failed: {value} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        value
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

    fn channel_row(home: &Path) -> (String, i64, String) {
        open(home)
            .query_row(
                "SELECT c.channel_id, c.generation,
                        (SELECT m.agent_id FROM memberships m
                         WHERE m.channel_id = c.channel_id LIMIT 1)
                 FROM channels c WHERE c.name = 'pilot'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("channel row")
    }

    fn seed_stale_outbox(home: &Path, body: &str) -> String {
        let (channel_id, generation, agent_id) = channel_row(home);
        let operation_id = Uuid::new_v4().to_string();
        let message_id = Uuid::new_v4().to_string();
        let payload = json!({
            "kind": "status",
            "recipient": null,
            "reply_to": null,
            "subject": "stale replay",
            "body": body,
        })
        .to_string();
        open(home)
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, retry_at, expires_at, result,
                  created_at, updated_at, remote_seq, allow_queue, queued_at,
                  uncertain_since, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', 'queued', NULL,
                         '2030-01-01T00:00:00Z', NULL, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', NULL, 1, '2026-01-01T00:00:00Z',
                         NULL, ?7)",
                rusqlite::params![
                    channel_id,
                    agent_id,
                    operation_id,
                    message_id,
                    generation,
                    "a".repeat(64),
                    payload
                ],
            )
            .expect("stale outbox");
        operation_id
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

    fn lifecycle(home: &Path, action: &str) -> Value {
        ok(
            home,
            &[
                "channel",
                "preview",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--action",
                action,
            ],
        )
    }

    fn apply(home: &Path, action: &str, preview: &Value) -> Value {
        let ticket = preview["data"]["ticket_id"]
            .as_str()
            .expect("ticket")
            .to_owned();
        let phrase = preview["data"]["phrase"]
            .as_str()
            .expect("phrase")
            .to_owned();
        ok(
            home,
            &[
                "channel",
                action,
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--ticket",
                &ticket,
                "--confirm",
                &phrase,
            ],
        )
    }

    #[test]
    fn archive_restore_and_purge_hold_the_returning_laptop() {
        if !enter_disposable() {
            return;
        }
        start_keyring();
        let server_dir = private_tempdir();
        let config = write_config(server_dir.path(), "127.0.0.1:0");
        let mut server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let origin = format!("http://{}", server.address);
        // Pin the bound address and public_origin in server.toml so restarts
        // keep the exact port without any initial bind-and-drop race.
        let pinned = fs::read_to_string(&config)
            .expect("read server.toml")
            .replace(
                "listen = \"127.0.0.1:0\"",
                &format!("listen = \"{}\"", server.address),
            );
        fs::write(&config, format!("public_origin = \"{origin}\"\n{pinned}"))
            .expect("pin server.toml");
        {
            let db = rusqlite::Connection::open(server.database()).expect("server db");
            db.busy_timeout(Duration::from_secs(5))
                .expect("busy timeout");
            db.execute(
                "INSERT OR REPLACE INTO server_settings (name, value, updated_at)
                 VALUES ('public_origin', ?1, '2026-01-01T00:00:00Z')",
                rusqlite::params![&origin],
            )
            .expect("public_origin");
        }

        // Desk signs in and creates the channel.
        let desk = home("desk");
        let desk_guard = start(&desk);
        login(&desk, &origin);
        let created = ok(
            &desk,
            &[
                "channel",
                "create",
                "pilot",
                "--profile",
                "eng",
                "--agent",
                "infra",
            ],
        );
        let old_channel_id = created["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        let workspace = private_tempdir();
        bind(&desk, workspace.path(), "pilot", "infra");

        // Synthetic content that must never survive the purge.
        let (status, exchanged) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, "synthetic-subject", ORG),
                "device": {"hostname_label": "synthetic-exit", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "{exchanged}");
        let access = exchanged["access_token"]
            .as_str()
            .expect("access token")
            .to_owned();
        let agent_id = created["data"]["agent_id"]
            .as_str()
            .expect("agent id")
            .to_owned();
        let (status, session) = post(
            server.address,
            "/v1/sessions",
            &json!({"channel_id": old_channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
            Some(&access),
        );
        assert_eq!(status, 201, "{session}");
        let session_id = session["session_id"]
            .as_str()
            .expect("session id")
            .to_owned();
        let purged_body = "desk content that must not survive the purge";
        let (status, published) = post(
            server.address,
            &format!("/v1/channels/{old_channel_id}/messages"),
            &json!({
                "message_id": Uuid::new_v4().to_string(),
                "operation_id": Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": session_id,
                "kind": "status",
                "subject": "synthetic status",
                "body": purged_body,
            }),
            Some(&access),
        );
        assert_eq!(status, 201, "{published}");

        // Laptop signs in with the same account, adopts the channel and syncs
        // the content before going offline.
        let laptop = home("laptop");
        let laptop_guard = start(&laptop);
        login(&laptop, &origin);
        ok(&laptop, &["channel", "list", "--all"]);
        bind(&laptop, workspace.path(), "pilot", "infra");
        ok(&laptop, &["channel", "start", "pilot", "--profile", "eng"]);
        wait_until(Duration::from_secs(30), "the laptop sync", || {
            let ingested: i64 = open(&laptop)
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE body = ?1",
                    rusqlite::params![purged_body],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            ingested >= 1
        });
        stop(&laptop, laptop_guard);

        // The laptop's own local row for the old channel; its history must
        // stay readable under the renamed row after the purge.
        let (laptop_old_channel_id, _, _) = channel_row(&laptop);
        // A stale queued send that was never published before the laptop
        // stopped.
        let stale_body = "laptop stale replay must never publish";
        let stale_operation = seed_stale_outbox(&laptop, stale_body);

        // The pre-purge backup still contains the channel and its content.
        let pre_output = private_tempdir();
        let pre_set = created_set(&backup_create(&config, pre_output.path()));

        // Desk archives, restores once and archives again for the purge.
        let archive = lifecycle(&desk, "archive");
        assert_eq!(archive["data"]["phase"].as_str(), Some("open"));
        let archived = apply(&desk, "archive", &archive);
        assert_eq!(archived["data"]["state"].as_str(), Some("archived"));
        let restore = lifecycle(&desk, "restore");
        assert_eq!(restore["data"]["phase"].as_str(), Some("archived"));
        let restored = apply(&desk, "restore", &restore);
        assert_eq!(restored["data"]["state"].as_str(), Some("open"));
        let rearchive = lifecycle(&desk, "archive");
        let rearchived = apply(&desk, "archive", &rearchive);
        assert_eq!(rearchived["data"]["state"].as_str(), Some("archived"));

        // Move the restore deadline into the past on the stopped server
        // (S7-R11) and purge through the CLI.
        let channel = old_channel_id.clone();
        server = restart_with(server, move |connection| {
            connection
                .execute(
                    "UPDATE channel_lifecycle
                     SET archived_at = '2026-01-01T00:00:00Z',
                         restore_deadline = '2026-01-02T00:00:00Z'
                     WHERE channel_id = ?1",
                    rusqlite::params![channel],
                )
                .expect("move the deadline into the past");
        });
        // A fresh sign-in clears the ten-minute purge gate.
        ok(&desk, &["profile", "logout", "--profile", "eng"]);
        login(&desk, &origin);
        let purge = lifecycle(&desk, "purge");
        let phrase = purge["data"]["phrase"].as_str().expect("phrase").to_owned();
        assert_eq!(phrase, format!("PURGE pilot {}", &old_channel_id[..8]));
        let requested = apply(&desk, "purge", &purge);
        let job_id = requested["data"]["job_id"]
            .as_str()
            .expect("job id")
            .to_owned();
        wait_until(Duration::from_secs(30), "the purge job", || {
            let status = ok(
                &desk,
                &["job", "status", &job_id, "--profile", "eng", "--json"],
            );
            status["data"]["phase"].as_str() == Some("completed")
        });
        let completed = ok(
            &desk,
            &["job", "status", &job_id, "--profile", "eng", "--json"],
        );
        assert_eq!(
            completed["data"]["outcome"].as_str(),
            Some("removed"),
            "{completed}"
        );
        assert_eq!(completed["data"]["report"]["live_rows"].as_i64(), Some(0));

        // The purged channel's recorded requester keeps the content-free
        // `channel status` read; the terminal phase is `purged` and no
        // lifecycle action can resurrect it.
        let status = ok(
            &desk,
            &[
                "channel",
                "status",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--json",
            ],
        );
        assert_eq!(status["data"]["phase"].as_str(), Some("purged"), "{status}");
        assert_eq!(
            status["data"]["purge_job"]["outcome"].as_str(),
            Some("removed"),
            "{status}"
        );

        // A backup after the purge carries the content-free tombstone.
        let post_output = private_tempdir();
        let post_set = created_set(&backup_create(&config, post_output.path()));
        let deletions_text =
            fs::read_to_string(post_set.join("deletions.jsonl")).expect("post-purge deletions log");
        assert!(deletions_text.contains(&old_channel_id), "{deletions_text}");
        for marker in [
            purged_body,
            stale_body,
            "pilot",
            "infra",
            "synthetic-subject",
        ] {
            assert!(
                !deletions_text.contains(marker),
                "the deletion log carries no {marker}"
            );
        }

        // Restore the pre-purge backup with the independent deletions log on a
        // replacement host. None of the purged content is served.
        let replacement_dir = private_tempdir();
        let restored_data = replacement_dir.path().join("restored-data");
        let restored_config = replacement_dir.path().join("server.toml");
        let seeds = [OrganisationSeed {
            id: ORG,
            name: "Synthetic",
            admin: "synthetic-subject",
        }];
        fs::write(
            &restored_config,
            config_text(&restored_data, "127.0.0.1:0", &seeds),
        )
        .expect("write restored config");
        let restore_output = backup_restore(
            &restored_config,
            &pre_set,
            &post_set.join("deletions.jsonl"),
        );
        assert_eq!(
            restore_output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&restore_output.stdout)
        );
        assert_eq!(
            envelope(&restore_output)["data"]["deletions"].as_u64(),
            Some(1)
        );
        let restored_server = TestServer::start(&restored_config, replacement_dir);
        wait_until_ready(restored_server.address);
        assert_eq!(
            restored_server.readiness["deletions_applied"].as_u64(),
            Some(1),
            "{}",
            restored_server.readiness
        );
        let database = restored_data.join("server.sqlite3");
        let connection = support::server::open_db(&database);
        let count = |sql: &str| -> i64 {
            connection
                .query_row(sql, [], |row| row.get(0))
                .expect("count")
        };
        assert_eq!(
            count(&format!(
                "SELECT COUNT(*) FROM channels WHERE channel_id = '{old_channel_id}'"
            )),
            0,
            "the purged channel row is gone"
        );
        assert_eq!(
            count(&format!(
                "SELECT COUNT(*) FROM messages WHERE body = '{purged_body}'"
            )),
            0,
            "no purged message survives"
        );
        assert_eq!(
            count(&format!(
                "SELECT COUNT(*) FROM messages WHERE body = '{stale_body}'"
            )),
            0,
            "the laptop stale send is never served"
        );
        assert_eq!(
            count(&format!(
                "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = '{old_channel_id}'"
            )),
            1,
            "the tombstone is the durable record"
        );
        let (status, channels) = get(restored_server.address, "/v1/channels", Some(&access));
        assert_eq!(status, 200, "{channels}");
        assert!(
            !channels["channels"]
                .as_array()
                .expect("channels")
                .iter()
                .any(|channel| channel["channel_id"].as_str() == Some(old_channel_id.as_str())),
            "the purged channel is not served: {channels}"
        );
        let (status, roster) = get(
            restored_server.address,
            &format!("/v1/channels/{old_channel_id}/roster"),
            Some(&access),
        );
        assert_eq!(
            status, 404,
            "the purged roster is the uniform 404: {roster}"
        );

        // A reused display name receives a fresh channel ID.
        let (status, reused) = post(
            restored_server.address,
            "/v1/channels",
            &json!({"name": "pilot", "agent": "infra"}),
            Some(&access),
        );
        assert_eq!(status, 201, "{reused}");
        assert_ne!(
            reused["channel_id"].as_str(),
            Some(old_channel_id.as_str()),
            "a reused name gets a new ID: {reused}"
        );

        // The desk creates a fresh `pilot` on the live server after the purge.
        // It gets a new immutable ID; the returning laptop adopts it once its
        // own purged row has freed the display name.
        let (status, exchanged_fresh) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, "synthetic-subject", ORG),
                "device": {
                    "hostname_label": "synthetic-exit-fresh",
                    "platform": "linux"
                },
            }),
            None,
        );
        assert_eq!(status, 200, "{exchanged_fresh}");
        let fresh_access = exchanged_fresh["access_token"]
            .as_str()
            .expect("fresh access token")
            .to_owned();
        let (status, fresh_channel) = post(
            server.address,
            "/v1/channels",
            &json!({"name": "pilot", "agent": "infra"}),
            Some(&fresh_access),
        );
        assert_eq!(status, 201, "{fresh_channel}");
        let new_channel_id = fresh_channel["channel_id"]
            .as_str()
            .expect("new channel id")
            .to_owned();
        let new_agent_id = fresh_channel["agent_id"]
            .as_str()
            .expect("new agent id")
            .to_owned();
        assert_ne!(
            new_channel_id, old_channel_id,
            "a reused name gets a fresh ID: {fresh_channel}"
        );
        // Reconciliation finds the profile's own agent from an open session, so
        // open one for `infra` before the laptop returns.
        let (status, fresh_session) = post(
            server.address,
            "/v1/sessions",
            &json!({
                "channel_id": new_channel_id,
                "agent_id": new_agent_id,
                "tool_label": "postquay",
            }),
            Some(&fresh_access),
        );
        assert_eq!(status, 201, "{fresh_session}");

        // The returning laptop replays its stale send and cursor. The purge
        // probe quarantines the stale row and marks the channel purged; nothing
        // is published and the channel cannot resurrect.
        let laptop_guard = start(&laptop);
        wait_until(
            Duration::from_secs(60),
            "the stale send is quarantined",
            || {
                let observed: String = open(&laptop)
                    .query_row(
                        "SELECT observed_state FROM channels WHERE channel_id = ?1",
                        rusqlite::params![&laptop_old_channel_id],
                        |row| row.get(0),
                    )
                    .unwrap_or_default();
                observed == "purged"
            },
        );
        let quarantined: i64 = open(&laptop)
            .query_row(
                "SELECT COUNT(*) FROM sync_quarantine
                 WHERE operation_id = ?1 AND reason = 'channel_purged'",
                rusqlite::params![&stale_operation],
                |row| row.get(0),
            )
            .expect("quarantine count");
        assert_eq!(
            quarantined, 1,
            "the stale send is quarantined, never replayed"
        );
        let outbox: i64 = open(&laptop)
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&stale_operation],
                |row| row.get(0),
            )
            .expect("outbox count");
        assert_eq!(outbox, 0, "the stale send is never left queued or accepted");
        let observed: String = open(&laptop)
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                rusqlite::params![&laptop_old_channel_id],
                |row| row.get(0),
            )
            .expect("observed state");
        assert_eq!(observed, "purged");

        // The purge renamed the laptop's old row and freed `pilot`; its history
        // stays readable under the deterministic tombstone name.
        let renamed: String = open(&laptop)
            .query_row(
                "SELECT name FROM channels WHERE channel_id = ?1",
                rusqlite::params![&laptop_old_channel_id],
                |row| row.get(0),
            )
            .expect("renamed purged row");
        assert!(renamed.starts_with("pilot~purged-"), "{renamed}");
        assert_ne!(renamed, "pilot");
        let old_history: i64 = open(&laptop)
            .query_row(
                "SELECT COUNT(*) FROM messages
                 WHERE channel_id = ?1 AND body = ?2",
                rusqlite::params![&laptop_old_channel_id, purged_body],
                |row| row.get(0),
            )
            .expect("old history");
        assert_eq!(
            old_history, 1,
            "the old history stays readable under the renamed row"
        );

        // The returning laptop adopts the new `pilot` with its fresh remote ID.
        ok(&laptop, &["channel", "list", "--all"]);
        wait_until(Duration::from_secs(30), "the new pilot is adopted", || {
            let count: i64 = open(&laptop)
                .query_row(
                    "SELECT COUNT(*) FROM channels
                     WHERE name = 'pilot' AND remote_channel_id = ?1",
                    rusqlite::params![&new_channel_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            count == 1
        });
        let new_local_channel_id: String = open(&laptop)
            .query_row(
                "SELECT channel_id FROM channels
                 WHERE name = 'pilot' AND remote_channel_id = ?1",
                rusqlite::params![&new_channel_id],
                |row| row.get(0),
            )
            .expect("adopted channel");
        assert_ne!(new_local_channel_id, laptop_old_channel_id);
        let bound = run(
            &laptop,
            &[
                "bind",
                workspace.path().to_str().expect("workspace"),
                "--channel",
                "pilot",
                "--agent",
                "infra",
            ],
        );
        let bound = envelope(&bound);
        assert!(bound["ok"].as_bool() == Some(true), "{bound}");
        assert_eq!(
            bound["data"]["remote_channel_id"].as_str(),
            Some(new_channel_id.as_str()),
            "the laptop binds the new channel ID: {bound}"
        );
        ok(&laptop, &["channel", "start", "pilot", "--profile", "eng"]);
        let new_history: i64 = open(&laptop)
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
                rusqlite::params![&new_local_channel_id],
                |row| row.get(0),
            )
            .expect("new history");
        assert_eq!(
            new_history, 0,
            "nothing of the old channel appears in the new one"
        );

        // The renamed row is still found by name for status and inspection, and
        // it can never be started.
        let status = run(
            &laptop,
            &[
                "channel",
                "status",
                "--profile",
                "eng",
                "--channel",
                &renamed,
                "--json",
            ],
        );
        assert_eq!(status.status.code(), Some(3), "the purged row is refused");
        assert_eq!(
            envelope(&status)["error"]["code"].as_str(),
            Some("channel_purged")
        );
        let start_old = run(
            &laptop,
            &["channel", "start", &renamed, "--profile", "eng", "--json"],
        );
        assert_eq!(start_old.status.code(), Some(3));
        assert_eq!(
            envelope(&start_old)["error"]["code"].as_str(),
            Some("channel_purged")
        );
        let queue = ok(
            &laptop,
            &[
                "queue",
                "list",
                "--channel",
                &renamed,
                "--profile",
                "eng",
                "--json",
            ],
        );
        assert_eq!(
            queue["data"]["quarantined_count"].as_u64(),
            Some(1),
            "the quarantined row is inspectable under the renamed name: {queue}"
        );
        let status = ok(
            &laptop,
            &[
                "channel",
                "status",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--json",
            ],
        );
        assert_eq!(status["data"]["phase"].as_str(), Some("open"), "{status}");
        let new_queue = ok(
            &laptop,
            &[
                "queue",
                "list",
                "--channel",
                "pilot",
                "--profile",
                "eng",
                "--json",
            ],
        );
        assert_eq!(
            new_queue["data"]["quarantined_count"].as_u64(),
            Some(0),
            "the new channel has nothing of the old one: {new_queue}"
        );
        // Export by the renamed name resolves the same purged row. The send the
        // purge set aside is the only copy left, so it is written out too.
        let export_dir = private_tempdir();
        let detached = ok(
            &laptop,
            &[
                "channel",
                "detach",
                "--profile",
                "eng",
                "--channel",
                &renamed,
                "--keep-held",
                "--export",
                export_dir.path().to_str().expect("export directory"),
                "--yes",
                "--json",
            ],
        );
        assert_eq!(
            detached["data"]["channel"].as_str(),
            Some(renamed.as_str()),
            "export resolves the renamed purged row: {detached}"
        );
        assert_eq!(
            detached["data"]["exported"].as_u64(),
            Some(1),
            "the send that was set aside is exported: {detached}"
        );

        // The live server has no stale content and no old channel.
        let live = support::server::open_db(server.database());
        let stale_rows: i64 = live
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE body = ?1",
                rusqlite::params![stale_body],
                |row| row.get(0),
            )
            .expect("stale rows");
        assert_eq!(stale_rows, 0, "the laptop stale send was never published");
        let old_rows: i64 = live
            .query_row(
                "SELECT COUNT(*) FROM channels WHERE channel_id = ?1",
                rusqlite::params![&old_channel_id],
                |row| row.get(0),
            )
            .expect("old rows");
        assert_eq!(
            old_rows, 0,
            "the laptop cannot resurrect the purged channel"
        );

        stop(&laptop, laptop_guard);
        stop(&desk, desk_guard);
        let _ = get(restored_server.address, "/v1/session", Some(&access));
    }
}
