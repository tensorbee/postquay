//! F-046 trim job status and cancellation through the real `postquay` client,
//! daemon and `postquay serve` binary.
//!
//! The test runs only inside a disposable Secret Service on Linux; native
//! macOS and Windows acceptance is deferred to F-065. Synthetic accounts, an
//! in-process OIDC issuer and disposable databases only. No real identity
//! provider, channel, message or credential is contacted. The message fixture
//! is written to a stopped server's SQLite database (S7-R11); time is never
//! overridden in production code.

#![cfg(target_os = "linux")]

mod support;

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::net::TcpListener;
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

fn start_service(home: &Path) -> ServiceGuard {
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

fn stop_service(home: &Path, mut guard: ServiceGuard) {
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
        "pq-trim-job-{name}-{}-{}",
        std::process::id(),
        &id[..8]
    ));
    fs::create_dir_all(&path).expect("state dir");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    path
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
    listener.local_addr().expect("local address").port()
}

#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use support::oidc::TestIssuer;
    use support::server::{TestServer, private_tempdir, wait_until_ready};

    const ENV_MARKER: &str = "POSTQUAY_F046_TRIM_MARKER";
    const TEST_NAME: &str = "acceptance::history_status_and_cancel_drive_a_real_trim_job";
    const ORG: &str = "46464646-4646-4646-8464-464646464646";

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
            "the disposable Secret Service trim-job flow failed"
        );
        false
    }

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).expect("create directory");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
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

    fn retry<T>(mut attempt: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(value) = attempt() {
                return value;
            }
            if Instant::now() >= deadline {
                panic!("the daemon worker did not become ready");
            }
            sleep(Duration::from_millis(50));
        }
    }

    fn preview(home: &Path) -> Value {
        retry(|| {
            let output = run(
                home,
                &[
                    "history",
                    "preview",
                    "--profile",
                    "eng",
                    "--channel",
                    "pilot",
                    "--scope",
                    "server",
                    "--before",
                    "2030-01-01T00:00:00Z",
                    "--json",
                ],
            );
            let value = envelope(&output);
            (output.status.success() && value["data"]["preview_id"].is_string()).then_some(value)
        })
    }

    fn job_status(home: &Path, job_id: &str) -> Value {
        ok(
            home,
            &["history", "status", job_id, "--profile", "eng", "--json"],
        )
    }

    #[test]
    fn history_status_and_cancel_drive_a_real_trim_job() {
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
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);

        let state = home("acceptance");
        let guard = start_service(&state);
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
        let agent_id = created["data"]["agent_id"]
            .as_str()
            .expect("agent id")
            .to_owned();

        // Seed one eligible message on a stopped server so the trim has work.
        let message_id = Uuid::new_v4().to_string();
        let channel = remote_channel_id.clone();
        let agent = agent_id.clone();
        let server = restart_with(server, move |connection| {
            let head: i64 = connection
                .query_row(
                    "SELECT head_seq FROM channels WHERE channel_id = ?1",
                    rusqlite::params![channel],
                    |row| row.get(0),
                )
                .expect("head");
            let seq = head + 1;
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, seq, event_id, kind, payload, created_at, actor_agent_id)
                     VALUES (?1, ?2, ?3, 'message_published', ?4,
                             '2026-01-01T00:00:00Z', ?5)",
                    rusqlite::params![
                        channel,
                        seq,
                        Uuid::new_v4().to_string(),
                        format!(
                            "{{\"message_id\":\"{message_id}\",\"kind\":\"status\",\"thread_id\":\"{message_id}\"}}"
                        ),
                        agent
                    ],
                )
                .expect("event");
            connection
                .execute(
                    "UPDATE channels SET head_seq = ?2 WHERE channel_id = ?1",
                    rusqlite::params![channel, seq],
                )
                .expect("head");
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, sender_agent_id, kind,
                      requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, ?3, 'status', 0, 'synthetic', 'synthetic',
                             '2026-01-01T00:00:00Z')",
                    rusqlite::params![channel, message_id, agent],
                )
                .expect("message");
        });

        // The preview and apply are the operator path; the status and cancel
        // commands are the job controls under test.
        let preview = preview(&state);
        let preview_id = preview["data"]["preview_id"]
            .as_str()
            .expect("preview id")
            .to_owned();
        let phrase = preview["data"]["phrase"]
            .as_str()
            .expect("phrase")
            .to_owned();
        let applied = ok(
            &state,
            &[
                "history",
                "apply",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--preview",
                &preview_id,
                "--confirm",
                &phrase,
                "--json",
            ],
        );
        let job_id = applied["data"]["job_id"]
            .as_str()
            .expect("job id")
            .to_owned();

        // Poll the job status until it reaches a terminal phase. The status is
        // content-free: no body, subject, name or path.
        let deadline = Instant::now() + Duration::from_secs(20);
        let terminal = loop {
            let status = job_status(&state, &job_id);
            let phase = status["data"]["phase"].as_str().unwrap_or_default();
            assert_eq!(status["data"]["kind"].as_str(), Some("trim"));
            let text = status.to_string();
            assert!(!text.contains("synthetic"), "status leaks content: {text}");
            assert!(!text.contains("/tmp"), "status leaks a path: {text}");
            if matches!(phase, "completed" | "failed" | "cancelled") {
                break status;
            }
            if Instant::now() >= deadline {
                panic!("the trim job did not finish: {status}");
            }
            sleep(Duration::from_millis(50));
        };
        assert_eq!(
            terminal["data"]["phase"].as_str(),
            Some("completed"),
            "{terminal}"
        );
        assert_eq!(terminal["data"]["committed"]["threads"].as_i64(), Some(1));
        assert_eq!(terminal["data"]["committed"]["messages"].as_i64(), Some(1));

        // A completed job cannot be cancelled; the CLI exits 2 with the
        // documented code.
        let output = run(
            &state,
            &["history", "cancel", &job_id, "--profile", "eng", "--json"],
        );
        assert_eq!(output.status.code(), Some(2), "cancel exit code");
        let value = envelope(&output);
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("job_not_cancellable"),
            "{value}"
        );

        stop_service(&state, guard);
        let _ = server.stop_gracefully();
    }
}
