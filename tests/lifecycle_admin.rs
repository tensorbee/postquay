//! F-040 lifecycle admin flow through the real `postquay` client and
//! `postquay serve` binary.
//!
//! The test runs only inside a disposable Secret Service on Linux; macOS and
//! Windows native acceptance is deferred to F-065. Synthetic accounts, an
//! in-process OIDC issuer and disposable databases only. No real identity
//! provider, channel or credential is contacted.

#![cfg(target_os = "linux")]

mod support;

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
    let output = run(home, args);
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
    let deadline = Instant::now() + Duration::from_secs(15);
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
    let deadline = Instant::now() + Duration::from_secs(5);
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

fn home(name: &str) -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!(
        "pq-lifecycle-{name}-{}-{}",
        std::process::id(),
        &id[..8]
    ));
    fs::create_dir_all(&path).expect("state dir");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    path
}

fn open(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(home.join("journal.sqlite")).expect("journal")
}

fn channel_state(home: &Path, name: &str) -> (String, String, i64) {
    open(home)
        .query_row(
            "SELECT desired_state, observed_state, generation FROM channels WHERE name = ?1",
            rusqlite::params![name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("channel row")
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
        .expect("write stdin");
    child.wait_with_output().expect("wait for session command")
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
    use std::io::Write;
    use std::net::TcpListener;
    use std::process::Stdio;
    use support::oidc::TestIssuer;
    use support::server::{TestServer, private_tempdir, wait_until_ready};

    const ENV_MARKER: &str = "POSTQUAY_F040_LIFECYCLE_MARKER";
    const TEST_NAME: &str =
        "acceptance::lifecycle_admin_requires_sign_in_and_keeps_the_channel_stopped";
    const ORG: &str = "77777777-7777-4777-8777-777777777778";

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
            eprintln!("SKIPPED: no disposable Secret Service");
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
            "the disposable Secret Service lifecycle flow failed"
        );
        false
    }

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).expect("create directory");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
    }

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
        listener.local_addr().expect("local address").port()
    }

    fn write_config(directory: &Path, listen: &str, origin: &str, issuer: &TestIssuer) -> PathBuf {
        let config = directory.join("server.toml");
        let text = format!(
            "public_origin = \"{origin}\"\n\
             [server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
             [auth]\nissuer = \"{}\"\nclient_id = \"postquay-client\"\n\
             allow_loopback_issuer = true\ndevice_code = true\n\
             access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
             [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
             bootstrap_admin_issuer = \"{}\"\nbootstrap_admin_subject = \"synthetic-subject\"\n",
            directory.display(),
            issuer.issuer(),
            issuer.issuer()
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
                "login",
                "--profile",
                "eng",
                "--origin",
                origin,
                "--device-code",
                "--yes",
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
            let connection = rusqlite::Connection::open(directory.path().join("server.sqlite3"))
                .expect("database");
            edit(&connection);
        }
        let config = directory.path().join("server.toml");
        let restarted = TestServer::start(&config, directory);
        wait_until_ready(restarted.address);
        restarted
    }

    #[test]
    fn lifecycle_admin_requires_sign_in_and_keeps_the_channel_stopped() {
        if !enter_disposable() {
            return;
        }
        start_keyring();
        let issuer = TestIssuer::start();
        let server_dir = private_tempdir();
        let port = free_port();
        let origin = format!("http://127.0.0.1:{port}");
        let config = write_config(
            server_dir.path(),
            &format!("127.0.0.1:{port}"),
            &origin,
            &issuer,
        );
        let mut server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);

        let state = home("acceptance");
        let guard = start(&state);
        let logged_in = login(&state, &origin);
        let account_id = logged_in["data"]["account"]["account_id"]
            .as_str()
            .expect("account")
            .to_owned();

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
        let workspace = private_tempdir();
        let binding = bind(&state, workspace.path(), "remote", "infra");

        // Preview returns the server phrase and the content-free local block.
        let preview = ok(
            &state,
            &[
                "channel",
                "preview",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--action",
                "archive",
            ],
        );
        assert_eq!(preview["data"]["action"].as_str(), Some("archive"));
        assert_eq!(preview["data"]["phase"].as_str(), Some("open"));
        let phrase = preview["data"]["phrase"]
            .as_str()
            .expect("phrase")
            .to_owned();
        assert_eq!(
            phrase,
            format!("ARCHIVE remote {}", &remote_channel_id[..8])
        );
        assert!(preview["data"]["ticket_id"].as_str().is_some());
        assert!(preview["data"]["local"]["queued"].as_i64().is_some());

        // A sign-in older than ten minutes is refused with `reauth_required`.
        let account = account_id.clone();
        server = restart_with(server, move |connection| {
            let updated = connection
                .execute(
                    "UPDATE refresh_credentials SET authenticated_at = '2026-01-01T00:00:00Z'
                     WHERE account_id = ?1 AND consumed_at IS NULL AND revoked_at IS NULL",
                    rusqlite::params![account],
                )
                .expect("age the sign-in");
            assert_eq!(updated, 1);
        });
        let refused = run(
            &state,
            &[
                "channel",
                "preview",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--action",
                "archive",
            ],
        );
        let value = envelope(&refused);
        assert_eq!(value["error"]["code"].as_str(), Some("reauth_required"));
        assert_eq!(refused.status.code(), Some(5));

        // A fresh sign-in clears the refusal.
        ok(&state, &["profile", "logout", "--profile", "eng"]);
        login(&state, &origin);
        let preview = ok(
            &state,
            &[
                "channel",
                "preview",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--action",
                "archive",
            ],
        );
        let phrase = preview["data"]["phrase"]
            .as_str()
            .expect("phrase")
            .to_owned();
        let ticket = preview["data"]["ticket_id"]
            .as_str()
            .expect("ticket")
            .to_owned();

        // Archive stops the channel and the daemon keeps it stopped.
        let archived = ok(
            &state,
            &[
                "channel",
                "archive",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--ticket",
                &ticket,
                "--confirm",
                &phrase,
            ],
        );
        assert_eq!(archived["data"]["state"].as_str(), Some("archived"));
        assert_eq!(archived["data"]["generation"].as_i64(), Some(2));
        wait_until(
            Duration::from_secs(10),
            "the archived journal state",
            || {
                let (desired, observed, _) = channel_state(&state, "remote");
                desired == "stopped" && observed == "archived"
            },
        );

        // A send observed as archived is refused locally before any queue row.
        let sent = session_run_stdin(
            &state,
            workspace.path(),
            &binding,
            &["agent", "send", "--stdin", "--json"],
            &json!({
                "operation_id": Uuid::new_v4().to_string(),
                "kind": "status",
                "subject": "",
                "body": "synthetic archived send",
                "allow_queue": true,
            })
            .to_string()
            .into_bytes(),
        );
        let value = envelope(&sent);
        assert_eq!(value["error"]["code"].as_str(), Some("channel_not_open"));
        assert_eq!(sent.status.code(), Some(2));
        let queued: i64 = open(&state)
            .query_row(
                "SELECT count(*) FROM outbox o JOIN channels c ON c.channel_id = o.channel_id
                 WHERE c.name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("outbox count");
        assert_eq!(queued, 0, "an archived send writes no queue row");

        // Restore reopens the server but leaves the binding stopped.
        let preview = ok(
            &state,
            &[
                "channel",
                "preview",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--action",
                "restore",
            ],
        );
        assert_eq!(preview["data"]["phase"].as_str(), Some("archived"));
        let phrase = preview["data"]["phrase"]
            .as_str()
            .expect("phrase")
            .to_owned();
        let ticket = preview["data"]["ticket_id"]
            .as_str()
            .expect("ticket")
            .to_owned();
        let restored = ok(
            &state,
            &[
                "channel",
                "restore",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--ticket",
                &ticket,
                "--confirm",
                &phrase,
            ],
        );
        assert_eq!(restored["data"]["state"].as_str(), Some("open"));
        assert_eq!(restored["data"]["generation"].as_i64(), Some(3));
        wait_until(
            Duration::from_secs(10),
            "the restored journal state",
            || {
                let (desired, observed, generation) = channel_state(&state, "remote");
                desired == "stopped" && observed == "stopped" && generation == 3
            },
        );

        // The coordinator is never reinstated by restore.
        let connection = rusqlite::Connection::open(server.database()).expect("server database");
        let holder: Option<String> = connection
            .query_row(
                "SELECT holder_agent_id FROM channel_coordinators WHERE channel_id = ?1",
                rusqlite::params![&remote_channel_id],
                |row| row.get(0),
            )
            .expect("coordinator");
        assert_eq!(holder, None);

        // An explicit start resumes the channel.
        ok(&state, &["channel", "start", "remote", "--profile", "eng"]);
        wait_until(Duration::from_secs(20), "the resumed channel", || {
            let (desired, observed, _) = channel_state(&state, "remote");
            desired == "running" && observed != "archived" && observed != "stopped"
        });

        // F-040 adds no local migration of its own; F-042 brings the journal to
        // schema 12 without any server-only lifecycle table; F-047 owns local 14; F-048 owns local 15; F-055 owns local 18; F-056 owns local 19.
        let journal = open(&state);
        let version: i64 = journal
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("journal version");
        assert_eq!(version, 19, "F-056 owns local migration 19");
        for table in ["channel_lifecycle", "lifecycle_tickets", "lifecycle_audit"] {
            let exists: bool = journal
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("table lookup");
            assert!(!exists, "{table} is server-only");
        }

        stop(&state, guard);
    }
}
