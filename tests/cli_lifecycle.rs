//! F-043 lifecycle CLI acceptance through the real `postquay` client and
//! `postquay serve` binary.
//!
//! The test runs only inside a disposable Secret Service on Linux; native
//! macOS and Windows acceptance is deferred to F-065. Synthetic accounts, an
//! one-use invites and disposable databases only. No real identity
//! provider, channel or credential is contacted. Time is never overridden; the
//! purge deadline is only moved by editing a stopped server's SQLite fixture
//! (S7-R11), and this test does not need to.

#![cfg(target_os = "linux")]

mod support;
use support::agent::{scratch, session_run_stdin};

use serde_json::Value;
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
    let output = support::server::approved_run(|| run(home, args));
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

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<Path> for TempHome {
    fn as_ref(&self) -> &Path {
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
        "pq-cli-lifecycle-{name}-{}-{}",
        std::process::id(),
        &id[..8]
    ));
    fs::create_dir_all(&path).expect("state dir");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    TempHome(path)
}

fn open(home: &Path) -> rusqlite::Connection {
    support::server::open_db(home.join("journal.sqlite"))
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

#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use support::server::{TestServer, invite_link, private_tempdir, wait_until_ready};

    const ENV_MARKER: &str = "POSTQUAY_F043_CLI_MARKER";
    const TEST_NAME: &str = "acceptance::offline_actions_stale_tickets_and_deadline_refuse_safely";
    const ORG: &str = "44444444-4444-4444-8444-444444444445";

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
            "the disposable Secret Service CLI lifecycle flow failed"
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

    #[test]
    fn offline_actions_stale_tickets_and_deadline_refuse_safely() {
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
        login(&state, &origin);
        let created = ok(
            &state,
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
        let workspace = private_tempdir();
        let binding = bind(&state, workspace.path(), "pilot", "infra");
        ok(&state, &["channel", "start", "pilot"]);
        let sent = session_run_stdin(
            &state,
            workspace.path(),
            &binding,
            &["agent", "send", "--stdin", "--json"],
            serde_json::json!({
                "operation_id": Uuid::new_v4().to_string(),
                "kind": "status",
                "subject": "synthetic status",
                "body": "synthetic content",
            })
            .to_string()
            .as_bytes(),
        );
        assert_eq!(envelope(&sent)["data"]["state"], "accepted", "{sent:?}");

        // Archive through the preview ticket and the exact phrase.
        let archive = lifecycle(&state, "archive");
        assert_eq!(archive["data"]["action"].as_str(), Some("archive"));
        assert_eq!(archive["data"]["phase"].as_str(), Some("open"));
        assert_eq!(
            archive["data"]["phrase"].as_str(),
            Some(format!("ARCHIVE pilot {}", &remote_channel_id[..8]).as_str())
        );
        let ticket = archive["data"]["ticket_id"]
            .as_str()
            .expect("ticket")
            .to_owned();
        let phrase = archive["data"]["phrase"]
            .as_str()
            .expect("phrase")
            .to_owned();
        let archived = ok(
            &state,
            &[
                "channel",
                "archive",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--ticket",
                &ticket,
                "--confirm",
                &phrase,
            ],
        );
        assert_eq!(archived["data"]["state"].as_str(), Some("archived"));

        // A ticket that expires before use is a stale preview with exit 6 and
        // nothing written. The expiry is moved only on the stopped server's
        // SQLite fixture (S7-R11); there is no production clock override.
        let restore = lifecycle(&state, "restore");
        assert_eq!(restore["data"]["phase"].as_str(), Some("archived"));
        let stale_ticket = restore["data"]["ticket_id"]
            .as_str()
            .expect("ticket")
            .to_owned();
        let stale_phrase = restore["data"]["phrase"]
            .as_str()
            .expect("phrase")
            .to_owned();
        let expire = stale_ticket.clone();
        let server = restart_with(server, move |connection| {
            connection
                .execute(
                    "UPDATE lifecycle_tickets
                     SET expires_at = '2026-01-01T00:00:00Z'
                     WHERE ticket_id = ?1",
                    rusqlite::params![expire],
                )
                .expect("expire the ticket");
        });
        let stale = run(
            &state,
            &[
                "channel",
                "restore",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--ticket",
                &stale_ticket,
                "--confirm",
                &stale_phrase,
            ],
        );
        assert_eq!(stale.status.code(), Some(6), "an expired ticket is stale");
        let stale = envelope(&stale);
        assert_eq!(stale["error"]["code"].as_str(), Some("stale_preview"));
        assert_eq!(
            stale["error"]["details"]["reason"].as_str(),
            Some("expired"),
            "{stale}"
        );

        // A purge before the restore deadline is blocked with the earliest time.
        let blocked = run(
            &state,
            &[
                "channel",
                "preview",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--action",
                "purge",
            ],
        );
        assert_eq!(blocked.status.code(), Some(2), "purge_blocked exits 2");
        let blocked = envelope(&blocked);
        assert_eq!(blocked["error"]["code"].as_str(), Some("purge_blocked"));
        assert!(
            blocked["error"]["details"]["earliest_purge_at"]
                .as_str()
                .is_some(),
            "{blocked}"
        );

        // Status reports the phase, devices, pending invitations and the local
        // pending block; a content-free read never carries a body or subject.
        let status = ok(
            &state,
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
        assert_eq!(status["data"]["phase"].as_str(), Some("archived"));
        assert!(status["data"]["devices"].is_array(), "{status}");
        assert!(status["data"]["unconfirmed_devices"].as_i64().is_some());
        assert!(status["data"]["pending_invitations"].as_i64().is_some());
        assert!(status["data"]["local"]["queued"].as_i64().is_some());
        for marker in ["synthetic status", "synthetic content", "infra"] {
            assert!(!status.to_string().contains(marker), "{marker} leaked");
        }

        // The server goes away. Reads fail retryable `remote_unavailable`;
        // mutations that may have committed are settled through the receipt and
        // report `uncertain_outcome` with the operation ID (S06). Nothing is
        // queued locally either way.
        drop(server);
        let preview = run(
            &state,
            &[
                "channel",
                "preview",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--action",
                "archive",
            ],
        );
        assert_eq!(
            preview.status.code(),
            Some(4),
            "offline preview is retryable"
        );
        assert_eq!(
            envelope(&preview)["error"]["code"].as_str(),
            Some("remote_unavailable")
        );
        for action in ["archive", "restore", "purge"] {
            let output = run(
                &state,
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
            );
            assert_eq!(output.status.code(), Some(7), "{action} is uncertain");
            let value = envelope(&output);
            assert_eq!(
                value["error"]["code"].as_str(),
                Some("uncertain_outcome"),
                "{action}: {value}"
            );
            assert!(
                value["error"]["operation_id"].as_str().is_some(),
                "{action} names the operation ID: {value}"
            );
        }
        let output = run(
            &state,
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
        assert_eq!(output.status.code(), Some(4));
        let value = envelope(&output);
        assert_eq!(value["error"]["code"].as_str(), Some("remote_unavailable"));
        let queued: i64 = open(&state)
            .query_row(
                "SELECT count(*) FROM outbox WHERE state <> 'accepted'",
                [],
                |row| row.get(0),
            )
            .expect("outbox count");
        assert_eq!(queued, 0, "an offline admin action queues nothing");

        // Detach is local: it succeeds offline with no server call, and
        // reattach rebinds the same membership without contacting the server.
        let detached = ok(
            &state,
            &[
                "channel",
                "detach",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--yes",
            ],
        );
        assert_eq!(detached["data"]["detached"].as_bool(), Some(true));
        let (observed, _) = open(&state)
            .query_row(
                "SELECT observed_state, desired_state FROM channels WHERE name = 'pilot'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .expect("channel row");
        assert_eq!(observed, "detached");
        let reattached = ok(
            &state,
            &[
                "channel",
                "reattach",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--root",
                workspace.path().to_str().expect("root"),
                "--agent",
                "infra",
                "--yes",
            ],
        );
        assert_eq!(reattached["data"]["reattached"].as_bool(), Some(true));
        let (observed, desired) = open(&state)
            .query_row(
                "SELECT observed_state, desired_state FROM channels WHERE name = 'pilot'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .expect("channel row");
        // The server reported an archive before the client went offline.
        assert_eq!(observed, "archived");
        assert_eq!(desired, "stopped");

        stop(&state, guard);
    }
}
