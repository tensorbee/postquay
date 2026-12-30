//! S08 exit demonstration, F-048 retention controls and automation.
//!
//! One real `postquay serve` binary, one-use invites and two
//! disposable homes ("desk" and "laptop") in one channel holding old resolved
//! threads, a recent open thread and new work. The laptop trims its local cache
//! while offline from the server; the desk trims the server with an
//! approval, preview ticket and TRIM phrase. A pre-trim backup is restored with
//! the exported deletion log, and the returning laptop clears retired bodies,
//! holds its queued reply `thread_retired` and delivers a legitimate new message
//! exactly once.
//!
//! Time moves only through a stopped server's SQLite fixture (S8-R11). The test
//! runs only inside a disposable Secret Service on Linux; native macOS and
//! Windows acceptance is deferred to F-065. Synthetic accounts, one-use
//! invites and disposable databases only. No real identity provider,
//! channel, backup or credential is contacted.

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

const ENV_MARKER: &str = "POSTQUAY_S08_EXIT_MARKER";
const TEST_NAME: &str = "acceptance::retention_controls_hold_the_returning_laptop";
const ORG: &str = "55555555-5555-4555-8555-555555555558";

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
    // One log for every start of the test.
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("daemon.log"))
        .expect("daemon log");
    let child = command(home)
        .args(["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().expect("the log twice")))
        .stderr(Stdio::from(log))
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
        "pq-exit-s08-{name}-{}-{}",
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

fn backup_deletions(config: &Path, out: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "backup",
            "deletions",
            "--config",
            config.to_str().expect("config path"),
            "--out",
            out.to_str().expect("out path"),
            "--json",
        ])
        .output()
        .expect("run backup deletions")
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
            "the disposable Secret Service S08 exit flow failed"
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

    fn add_member(server: &TestServer, admin_token: &str, subject: &str) {
        let (status, body) = post(
            server.address,
            "/v1/admin/members",
            &json!({"role": "member", "kind": "human", "name": subject}),
            Some(admin_token),
        );
        assert_eq!(status, 201, "add member failed: {body}");
    }

    fn join_member(
        server: &TestServer,
        admin_token: &str,
        channel_id: &str,
        subject: &str,
        agent_name: &str,
    ) -> (String, String) {
        add_member(server, admin_token, subject);
        let hostname = format!("{subject}-host");
        let (status, exchanged) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, subject, ORG),
                "device": {"hostname_label": hostname, "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "member exchange failed: {exchanged}");
        let member_token = exchanged["access_token"]
            .as_str()
            .expect("member token")
            .to_owned();
        let account_id = exchanged["account"]["account_id"]
            .as_str()
            .expect("member account")
            .to_owned();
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
            Some(&member_token),
        );
        assert_eq!(status, 200, "{redeemed}");
        let agent_id = redeemed["agent_id"].as_str().expect("agent").to_owned();
        (member_token, agent_id)
    }

    fn reply_digest(message_id: &str, reply_to: &str, body: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        for (index, field) in [message_id, "answer", "", reply_to, "", body]
            .iter()
            .enumerate()
        {
            if index > 0 {
                hasher.update([0]);
            }
            hasher.update(field.as_bytes());
        }
        format!("{:x}", hasher.finalize())
    }

    fn seed_queued_reply(
        home: &Path,
        channel_id: &str,
        agent_id: &str,
        generation: i64,
        reply_to: &str,
        operation_id: &str,
        message_id: &str,
    ) {
        let body = "queued reply that must never publish";
        let payload = json!({
            "kind": "answer",
            "recipient": null,
            "reply_to": reply_to,
            "subject": "",
            "body": body,
        })
        .to_string();
        open(home)
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, allow_queue, queued_at, expires_at,
                  payload, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', 'queued', 1,
                         '2026-01-01T00:00:00Z', '2030-01-01T00:00:00Z', ?7,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![
                    channel_id,
                    agent_id,
                    operation_id,
                    message_id,
                    generation,
                    reply_digest(message_id, reply_to, body),
                    payload
                ],
            )
            .expect("queued reply");
    }

    fn restart_with(server: TestServer, edit: impl FnOnce(&rusqlite::Connection)) -> TestServer {
        let (status, log, directory) = server.stop_keep_directory();
        assert_eq!(status.and_then(|status| status.code()), Some(0));
        // The messages were sent to this process.
        assert!(!log.is_empty(), "there is a log to look at");
        assert!(!log.contains("retired body"), "{log}");
        assert!(!log.contains("queued reply"), "{log}");
        {
            let connection = support::server::open_db(directory.path().join("server.sqlite3"));
            edit(&connection);
        }
        let config = directory.path().join("server.toml");
        let restarted = TestServer::start(&config, directory);
        wait_until_ready(restarted.address);
        restarted
    }

    fn admin_token(server: &TestServer) -> String {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, "synthetic-subject", ORG),
                "device": {"hostname_label": "synthetic-exit", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "admin exchange failed: {body}");
        body["access_token"]
            .as_str()
            .expect("admin access token")
            .to_owned()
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
        assert_eq!(status, 201, "session creation failed: {session}");
        session["session_id"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    fn channel_generation(server: &TestServer, token: &str, channel_id: &str) -> i64 {
        let (status, detail) = get(
            server.address,
            &format!("/v1/channels/{channel_id}"),
            Some(token),
        );
        assert_eq!(status, 200, "channel detail failed: {detail}");
        detail["generation"].as_i64().expect("generation")
    }

    fn publish_status(
        server: &TestServer,
        token: &str,
        channel_id: &str,
        session_id: &str,
        generation: i64,
        body: &str,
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
                "kind": "status",
                "subject": "synthetic status",
                "body": body,
            }),
            Some(token),
        );
        assert_eq!(status, 201, "publish failed: {published}");
        message_id
    }

    fn publish_question(
        server: &TestServer,
        token: &str,
        channel_id: &str,
        session_id: &str,
        generation: i64,
        body: &str,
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
                "subject": "synthetic open question",
                "body": body,
            }),
            Some(token),
        );
        assert_eq!(status, 201, "publish failed: {published}");
        message_id
    }

    fn history_preview(home: &Path, profile: &str, channel: &str, before: &str) -> Value {
        ok(
            home,
            &[
                "history",
                "preview",
                "--profile",
                profile,
                "--channel",
                channel,
                "--scope",
                "server",
                "--before",
                before,
                "--json",
            ],
        )
    }

    fn history_apply(home: &Path, profile: &str, channel: &str, preview: &Value) -> Value {
        let preview_id = preview["data"]["preview_id"]
            .as_str()
            .expect("preview id")
            .to_owned();
        let phrase = preview["data"]["phrase"]
            .as_str()
            .expect("phrase")
            .to_owned();
        ok(
            home,
            &[
                "history",
                "apply",
                "--profile",
                profile,
                "--channel",
                channel,
                "--preview",
                &preview_id,
                "--confirm",
                &phrase,
                "--json",
            ],
        )
    }

    fn wait_for_trim(home: &Path, profile: &str, job_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let value = ok(
                home,
                &["history", "status", job_id, "--profile", profile, "--json"],
            );
            if matches!(
                value["data"]["phase"].as_str(),
                Some("completed") | Some("failed")
            ) {
                assert_eq!(
                    value["data"]["phase"].as_str(),
                    Some("completed"),
                    "{value}"
                );
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "the trim job did not finish: {value}"
            );
            sleep(Duration::from_millis(25));
        }
    }

    fn wait_lag_zero(home: &Path, limit: Duration) {
        let deadline = Instant::now() + limit;
        loop {
            let output = run(home, &["sync", "status", "--json"]);
            let value = envelope(&output);
            if output.status.success()
                && let Some(channel) = value["data"]["channels"].get(0)
                && channel["lag"].as_i64() == Some(0)
                && channel["state"].as_str() == Some("idle")
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "sync status did not reach lag 0: {value}"
            );
            sleep(Duration::from_millis(25));
        }
    }

    fn message_row(
        home: &Path,
        message_id: &str,
    ) -> (String, String, Option<String>, Option<String>) {
        open(home)
            .query_row(
                "SELECT subject, body, evicted_at, eviction_reason
                 FROM messages WHERE message_id = ?1",
                rusqlite::params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("message row")
    }

    fn local_ids(home: &Path) -> (String, String, i64) {
        open(home)
            .query_row(
                "SELECT c.channel_id, m.agent_id, c.generation
                 FROM channels c
                 JOIN memberships m ON m.channel_id = c.channel_id AND m.origin = 'remote_self'
                 WHERE c.name = 'pilot'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("local ids")
    }

    #[test]
    fn retention_controls_hold_the_returning_laptop() {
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

        // Desk signs in, creates the channel and binds a workspace.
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
        let remote_channel_id = created["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        let channel_agent_id = created["data"]["agent_id"]
            .as_str()
            .expect("agent id")
            .to_owned();
        let workspace = private_tempdir();
        bind(&desk, workspace.path(), "pilot", "infra");

        // The desk publishes an old resolved thread, a recent open thread and
        // later a new message. The old thread is backdated through a stopped
        // server fixture, never a clock override.
        let access = admin_token(&server);
        let generation = channel_generation(&server, &access, &remote_channel_id);
        let session = create_session(&server, &access, &remote_channel_id, &channel_agent_id);
        let retired_one = publish_status(
            &server,
            &access,
            &remote_channel_id,
            &session,
            generation,
            "retired body one that must disappear",
        );
        let retired_two = publish_status(
            &server,
            &access,
            &remote_channel_id,
            &session,
            generation,
            "retired body two that must disappear",
        );
        let (member_token, member_agent_id) = join_member(
            &server,
            &access,
            &remote_channel_id,
            "subject-helper",
            "helper",
        );
        let member_session =
            create_session(&server, &member_token, &remote_channel_id, &member_agent_id);
        let open_id = publish_question(
            &server,
            &member_token,
            &remote_channel_id,
            &member_session,
            generation,
            "open question that must stay",
        );

        // Backdate the old thread on the stopped server so the laptop's local
        // preview and the desk's server preview both see it as older than the
        // cutoff. No clock override exists.
        let channel = remote_channel_id.clone();
        let retired_one_fixture = retired_one.clone();
        let retired_two_fixture = retired_two.clone();
        server = restart_with(server, move |connection| {
            let message_trigger: String = connection
                .query_row(
                    "SELECT sql FROM sqlite_master
                     WHERE type = 'trigger' AND name = 'messages_immutable_update'",
                    [],
                    |row| row.get(0),
                )
                .expect("message trigger");
            let event_trigger: String = connection
                .query_row(
                    "SELECT sql FROM sqlite_master
                     WHERE type = 'trigger' AND name = 'events_immutable_update'",
                    [],
                    |row| row.get(0),
                )
                .expect("event trigger");
            connection
                .execute_batch(&format!(
                    "DROP TRIGGER messages_immutable_update;
                     DROP TRIGGER events_immutable_update;
                     UPDATE messages SET created_at = '2020-01-01T00:00:00Z'
                     WHERE channel_id = '{channel}'
                       AND message_id IN ('{retired_one_fixture}', '{retired_two_fixture}');
                     UPDATE events SET created_at = '2020-01-01T00:00:00Z'
                     WHERE channel_id = '{channel}'
                       AND json_extract(payload, '$.message_id')
                           IN ('{retired_one_fixture}', '{retired_two_fixture}');"
                ))
                .expect("backdate old thread");
            connection
                .execute_batch(&message_trigger)
                .expect("restore message trigger");
            connection
                .execute_batch(&event_trigger)
                .expect("restore event trigger");
        });

        // Desk starts its channel so it holds a local copy too. The server trim
        // must clear both devices, not only the laptop.
        ok(&desk, &["channel", "start", "pilot", "--profile", "eng"]);
        wait_until(Duration::from_secs(30), "the desk sync", || {
            let ingested: i64 = open(&desk)
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE body IN (?1, ?2)",
                    rusqlite::params![
                        "retired body one that must disappear",
                        "retired body two that must disappear"
                    ],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            ingested >= 2
        });

        // Laptop signs in with the same account, adopts the channel, syncs the
        // old and open threads, then goes offline from the server.
        let laptop = home("laptop");
        let laptop_guard = start(&laptop);
        login(&laptop, &origin);
        ok(&laptop, &["channel", "list", "--all"]);
        bind(&laptop, workspace.path(), "pilot", "infra");
        ok(&laptop, &["channel", "start", "pilot", "--profile", "eng"]);
        wait_until(Duration::from_secs(30), "the laptop sync", || {
            let ingested: i64 = open(&laptop)
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE body IN (?1, ?2)",
                    rusqlite::params![
                        "retired body one that must disappear",
                        "retired body two that must disappear"
                    ],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            ingested >= 2
        });
        ok(&laptop, &["channel", "stop", "pilot", "--profile", "eng"]);

        // The laptop trims only its local cache while its channel is stopped.
        let local_preview = ok(
            &laptop,
            &[
                "history",
                "preview",
                "--channel",
                "pilot",
                "--scope",
                "local",
                "--older-than",
                "90d",
                "--json",
            ],
        );
        assert_eq!(local_preview["data"]["counts"]["threads"].as_i64(), Some(2));
        let local_preview_id = local_preview["data"]["preview_id"]
            .as_str()
            .expect("local preview id")
            .to_owned();
        let local_apply = ok(
            &laptop,
            &["history", "apply", "--preview", &local_preview_id, "--json"],
        );
        assert_eq!(local_apply["data"]["state"].as_str(), Some("completed"));
        for message_id in [&retired_one, &retired_two] {
            let (_, body, evicted, _) = message_row(&laptop, message_id);
            assert_eq!(body, "", "the laptop cleared its retired copy");
            assert!(evicted.is_some());
        }
        // The desk's server copy is untouched by the laptop's local trim.
        let connection = support::server::open_db(server.database());
        let desk_copy: String = connection
            .query_row(
                "SELECT body FROM messages WHERE message_id = ?1",
                rusqlite::params![retired_one],
                |row| row.get(0),
            )
            .expect("desk copy");
        assert_eq!(desk_copy, "retired body one that must disappear");

        // Stop the laptop before the server trim. Its queued reply to the
        // retired thread is durable work the returning daemon must hold.
        stop(&laptop, laptop_guard);
        let (laptop_channel_id, laptop_agent_id, laptop_generation) = local_ids(&laptop);
        let reply_operation = Uuid::new_v4().to_string();
        let reply_message_id = Uuid::new_v4().to_string();
        seed_queued_reply(
            &laptop,
            &laptop_channel_id,
            &laptop_agent_id,
            laptop_generation,
            &retired_one,
            &reply_operation,
            &reply_message_id,
        );

        // A pre-trim backup holds the old content.
        let pre_output = private_tempdir();
        let pre_set = created_set(&backup_create(&config, pre_output.path()));

        // Trim the server with a fresh sign-in, preview ticket and TRIM phrase.
        ok(&desk, &["profile", "logout", "--profile", "eng"]);
        login(&desk, &origin);
        let preview = history_preview(&desk, "eng", "pilot", "2025-01-01T00:00:00Z");
        assert_eq!(preview["data"]["counts"]["threads"].as_i64(), Some(2));
        let trimmed = history_apply(&desk, "eng", "pilot", &preview);
        let job_id = trimmed["data"]["job_id"]
            .as_str()
            .expect("job id")
            .to_owned();
        let completed = wait_for_trim(&desk, "eng", &job_id);
        assert_eq!(completed["data"]["kind"].as_str(), Some("trim"));
        let revision: i64 = support::server::open_db(server.database())
            .query_row(
                "SELECT revision FROM channel_retention WHERE channel_id = ?1",
                rusqlite::params![remote_channel_id],
                |row| row.get(0),
            )
            .expect("retention revision");
        assert_eq!(
            revision, 1,
            "the server trim retired the old thread: {completed}"
        );

        // The open thread, members, roles, coordinator and channel ID stay.
        let (status, detail) = get(
            server.address,
            &format!("/v1/channels/{remote_channel_id}"),
            Some(&access),
        );
        assert_eq!(status, 200, "{detail}");
        assert_eq!(
            detail["channel_id"].as_str(),
            Some(remote_channel_id.as_str())
        );
        let open_body: String = support::server::open_db(server.database())
            .query_row(
                "SELECT body FROM messages WHERE message_id = ?1",
                rusqlite::params![open_id],
                |row| row.get(0),
            )
            .expect("open thread");
        assert_eq!(open_body, "open question that must stay");

        // A post-trim backup exports the durable deletion log with no content.
        let post_output = private_tempdir();
        let post_set = created_set(&backup_create(&config, post_output.path()));
        let deletions = post_output.path().join("deletions.jsonl");
        let exported = backup_deletions(&config, &deletions);
        assert_eq!(
            exported.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&exported.stdout)
        );
        let deletions_text = fs::read_to_string(&deletions).expect("deletion log");
        for marker in [
            "retired body one",
            "retired body two",
            "open question that must stay",
            "pilot",
            "infra",
        ] {
            assert!(
                !deletions_text.contains(marker),
                "the deletion log carries no {marker}"
            );
        }
        assert!(
            deletions_text.contains(&remote_channel_id),
            "{deletions_text}"
        );
        let _ = post_set;

        // A legitimate new message lands after the trim. It must be delivered
        // exactly once when the laptop reconnects with a stale cursor.
        let fresh_id = publish_status(
            &server,
            &access,
            &remote_channel_id,
            &session,
            generation,
            "legitimate new message",
        );

        let laptop_guard = start(&laptop);
        ok(&laptop, &["channel", "start", "pilot", "--profile", "eng"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let value = ok(&laptop, &["sync", "status", "--json"]);
            let channel = &value["data"]["channels"][0];
            if channel["retirement_applied_revision"].as_i64().unwrap_or(0) >= 1
                && channel["retention_revision"].as_i64().unwrap_or(0) >= 1
            {
                break;
            }
            if Instant::now() >= deadline {
                let log = fs::read_to_string(laptop.join("daemon.log")).unwrap_or_default();
                panic!("the retirement feed did not apply: status={value} log={log}");
            }
            sleep(Duration::from_millis(50));
        }
        wait_lag_zero(&laptop, Duration::from_secs(30));
        // Force the desk's stream to re-read the retirement feed.
        ok(&desk, &["channel", "stop", "pilot", "--profile", "eng"]);
        ok(&desk, &["channel", "start", "pilot", "--profile", "eng"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let value = ok(&desk, &["sync", "status", "--json"]);
            let channel = &value["data"]["channels"][0];
            if channel["retirement_applied_revision"].as_i64().unwrap_or(0) >= 1 {
                break;
            }
            if Instant::now() >= deadline {
                panic!("the desk retirement feed did not apply: status={value}");
            }
            sleep(Duration::from_millis(50));
        }
        wait_lag_zero(&desk, Duration::from_secs(30));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let outbox: i64 = open(&laptop)
                .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))
                .unwrap_or(1);
            let held: i64 = open(&laptop)
                .query_row(
                    "SELECT COUNT(*) FROM held_drafts WHERE operation_id = ?1",
                    rusqlite::params![reply_operation],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            if outbox == 0 && held == 1 {
                break;
            }
            if Instant::now() >= deadline {
                let outbox_state: Option<String> = open(&laptop)
                    .query_row(
                        "SELECT state FROM outbox WHERE operation_id = ?1",
                        rusqlite::params![reply_operation],
                        |row| row.get(0),
                    )
                    .ok();
                let outbox_result: Option<String> = open(&laptop)
                    .query_row(
                        "SELECT result FROM outbox WHERE operation_id = ?1",
                        rusqlite::params![reply_operation],
                        |row| row.get(0),
                    )
                    .ok();
                let held_reason: Option<String> = open(&laptop)
                    .query_row(
                        "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                        rusqlite::params![reply_operation],
                        |row| row.get(0),
                    )
                    .ok();
                let log = fs::read_to_string(laptop.join("daemon.log")).unwrap_or_default();
                panic!(
                    "the queued reply did not settle: outbox={outbox} state={outbox_state:?} result={outbox_result:?} held={held} reason={held_reason:?} log={log}"
                );
            }
            sleep(Duration::from_millis(50));
        }

        // Retired copies stay gone on the laptop and the desk, and the queued
        // reply is held `thread_retired` without a publish.
        for home_path in [&laptop, &desk] {
            for message_id in [&retired_one, &retired_two] {
                let (_, body, evicted, reason) = message_row(home_path, message_id);
                assert_eq!(body, "", "the retired body stays cleared");
                assert!(evicted.is_some());
                assert_eq!(reason.as_deref(), Some("server_retirement"));
            }
        }
        let (fresh_body, fresh_evicted): (String, Option<String>) = open(&laptop)
            .query_row(
                "SELECT body, evicted_at FROM messages WHERE message_id = ?1",
                rusqlite::params![fresh_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("fresh row");
        assert_eq!(fresh_body, "legitimate new message");
        assert_eq!(fresh_evicted, None);
        let copies: i64 = open(&laptop)
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE body = 'legitimate new message'",
                [],
                |row| row.get(0),
            )
            .expect("copies");
        assert_eq!(copies, 1, "exactly-once delivery");
        let queued: i64 = open(&laptop)
            .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))
            .expect("outbox");
        assert_eq!(queued, 0, "the reply left the outbox");
        let held_reason: String = open(&laptop)
            .query_row(
                "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                rusqlite::params![reply_operation],
                |row| row.get(0),
            )
            .expect("held draft");
        assert_eq!(held_reason, "thread_retired");
        let published: i64 = support::server::open_db(server.database())
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE message_id = ?1",
                rusqlite::params![reply_message_id],
                |row| row.get(0),
            )
            .expect("published count");
        assert_eq!(published, 0, "a retired thread's reply is never sent");

        // The server and both devices carry no retired content in logs or
        // output; the status read is content-free.
        let status = ok(&laptop, &["sync", "status", "--json"]);
        stop(&laptop, laptop_guard);
        stop(&desk, desk_guard);
        let log = |home: &Path| fs::read_to_string(home.join("daemon.log")).expect("log");
        let logs = [log(&laptop), log(&desk)];
        for told in logs.into_iter().chain([status.to_string()]) {
            assert!(!told.is_empty(), "there is something to look at");
            assert!(!told.contains("retired body"), "{told}");
            assert!(!told.contains("queued reply"), "{told}");
        }

        // Restore the pre-trim backup with the exported deletion log on a
        // replacement host. None of the retired content is served.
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
        let restored = backup_restore(&restored_config, &pre_set, &deletions);
        assert_eq!(
            restored.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&restored.stdout)
        );
        let restored_server = TestServer::start(&restored_config, replacement_dir);
        wait_until_ready(restored_server.address);
        let database = restored_data.join("server.sqlite3");
        let connection = support::server::open_db(&database);
        for body in [
            "retired body one that must disappear",
            "retired body two that must disappear",
            "queued reply that must never publish",
        ] {
            let count: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE body = ?1",
                    rusqlite::params![body],
                    |row| row.get(0),
                )
                .expect("count");
            assert_eq!(count, 0, "no retired content survives: {body}");
        }
        let open_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE body = 'open question that must stay'",
                [],
                |row| row.get(0),
            )
            .expect("open count");
        assert_eq!(open_count, 1, "the open thread survives");
        for stopped in [restored_server, server] {
            let (_, log) = stopped.stop_gracefully();
            assert!(!log.is_empty(), "there is a log to look at");
            assert!(!log.contains("retired body"), "{log}");
            assert!(!log.contains("queued reply"), "{log}");
        }
    }
}
