//! F-041 `postquay job status` against the real `postquay serve` binary.
//!
//! The test runs only inside a disposable Secret Service on Linux; native
//! macOS and Windows acceptance is deferred to F-065. Synthetic accounts, an
//! in-process OIDC issuer and disposable databases only. No real identity
//! provider, channel, backup or credential is contacted.

#![cfg(target_os = "linux")]

mod support;

use serde_json::{Value, json};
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
        "pq-purge-job-{name}-{}-{}",
        std::process::id(),
        &id[..8]
    ));
    fs::create_dir_all(&path).expect("state dir");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    path
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
    listener.local_addr().expect("local address").port()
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

fn job_status(home: &Path, job_id: &str) -> Value {
    ok(
        home,
        &["job", "status", job_id, "--profile", "eng", "--json"],
    )
}

fn phase(home: &Path, job_id: &str) -> String {
    job_status(home, job_id)["data"]["phase"]
        .as_str()
        .expect("phase")
        .to_owned()
}

#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use support::oidc::TestIssuer;
    use support::server::{TestServer, get, post, private_tempdir, wait_until_ready};

    const ENV_MARKER: &str = "POSTQUAY_F041_PURGE_JOB_MARKER";
    const TEST_NAME: &str = "acceptance::job_status_reports_progress_and_a_terminal_outcome";
    const ORG: &str = "66666666-6666-4666-8666-666666666667";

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
            "the disposable Secret Service purge job flow failed"
        );
        false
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

    fn access_token(
        server: &TestServer,
        issuer: &TestIssuer,
        subject: &str,
        nonce: &str,
    ) -> String {
        let token = issuer.browser_token(subject, nonce);
        let body = json!({
            "id_token": token,
            "flow": "browser",
            "nonce": nonce,
            "organisation_id": ORG,
            "device": {"hostname_label": "synthetic-host", "platform": "linux"},
        });
        let (status, value) = post(server.address, "/v1/auth/exchange", &body, None);
        assert_eq!(status, 200, "exchange failed: {value}");
        value["access_token"]
            .as_str()
            .expect("access token")
            .to_owned()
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

    fn write_lease(directory: &Path, id: &str, expires_at: &str) {
        let maintenance = directory.join("maintenance");
        fs::create_dir_all(&maintenance).expect("maintenance dir");
        fs::write(
            maintenance.join(format!("lease-{id}.json")),
            json!({"expires_at": expires_at}).to_string(),
        )
        .expect("lease");
    }

    fn remove_lease(directory: &Path, id: &str) {
        let _ = fs::remove_file(
            directory
                .join("maintenance")
                .join(format!("lease-{id}.json")),
        );
    }

    #[test]
    fn job_status_reports_progress_and_a_terminal_outcome() {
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
        let guard = start(&state);
        let logged_in = login(&state, &origin);
        assert!(
            logged_in["data"]["account"]["account_id"]
                .as_str()
                .is_some()
        );

        let token = access_token(&server, &issuer, "synthetic-subject", "nonce-job");
        let (status, channel) = post(
            server.address,
            "/v1/channels",
            &json!({"name": "pilot", "agent": "infra"}),
            Some(&token),
        );
        assert_eq!(status, 201, "{channel}");
        let channel_id = channel["channel_id"]
            .as_str()
            .expect("channel id")
            .to_owned();
        let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
        let (status, session) = post(
            server.address,
            "/v1/sessions",
            &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
            Some(&token),
        );
        assert_eq!(status, 201, "{session}");
        let session_id = session["session_id"]
            .as_str()
            .expect("session id")
            .to_owned();
        let (status, published) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/messages"),
            &json!({
                "message_id": Uuid::new_v4().to_string(),
                "operation_id": Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": session_id,
                "kind": "status",
                "subject": "synthetic status",
                "body": "synthetic content that must not leak",
            }),
            Some(&token),
        );
        assert_eq!(status, 201, "{published}");

        let (status, preview) = post(
            server.address,
            &format!("/v1/admin/channels/{channel_id}/preview"),
            &json!({"action": "archive"}),
            Some(&token),
        );
        assert_eq!(status, 200, "{preview}");
        let ticket = preview["ticket_id"].as_str().expect("ticket").to_owned();
        let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
        let (status, archived) = post(
            server.address,
            &format!("/v1/admin/channels/{channel_id}/archive"),
            &json!({
                "operation_id": Uuid::new_v4().to_string(),
                "ticket_id": ticket,
                "confirm": phrase,
            }),
            Some(&token),
        );
        assert_eq!(status, 200, "{archived}");

        let channel = channel_id.clone();
        let server = restart_with(server, move |connection| {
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
        let directory = server
            .directory
            .as_ref()
            .expect("directory")
            .path()
            .to_path_buf();
        write_lease(&directory, "job", "2030-01-01T00:00:00Z");

        let (status, purge_preview) = post(
            server.address,
            &format!("/v1/admin/channels/{channel_id}/preview"),
            &json!({"action": "purge"}),
            Some(&token),
        );
        assert_eq!(status, 200, "{purge_preview}");
        assert_eq!(purge_preview["action"].as_str(), Some("purge"));
        assert_eq!(
            purge_preview["phrase"].as_str(),
            Some(format!("PURGE pilot {}", &channel_id[..8]).as_str())
        );
        assert_eq!(
            purge_preview["impact"]["backup_in_progress"].as_bool(),
            Some(true)
        );
        let ticket = purge_preview["ticket_id"]
            .as_str()
            .expect("ticket")
            .to_owned();
        let phrase = purge_preview["phrase"].as_str().expect("phrase").to_owned();
        let (status, requested) = post(
            server.address,
            &format!("/v1/admin/channels/{channel_id}/purge"),
            &json!({
                "operation_id": Uuid::new_v4().to_string(),
                "ticket_id": ticket,
                "confirm": phrase,
            }),
            Some(&token),
        );
        assert_eq!(status, 200, "{requested}");
        let job_id = requested["job_id"].as_str().expect("job id").to_owned();

        // The CLI reads progress through the service worker, not a shortcut.
        wait_until(Duration::from_secs(15), "draining", || {
            let status = job_status(&state, &job_id);
            status["data"]["phase"].as_str() == Some("draining")
                && status["data"]["checkpoint"]["waiting_on"].as_str() == Some("backup")
        });
        let draining = job_status(&state, &job_id);
        assert_eq!(
            draining["data"]["checkpoint"]["held_backups"].as_i64(),
            Some(1),
            "{draining}"
        );
        assert_eq!(
            draining["data"]["checkpoint"]["open_streams"].as_i64(),
            Some(0)
        );

        remove_lease(&directory, "job");
        wait_until(Duration::from_secs(30), "completed", || {
            phase(&state, &job_id) == "completed"
        });
        let completed = job_status(&state, &job_id);
        let data = &completed["data"];
        assert_eq!(data["outcome"].as_str(), Some("removed"), "{completed}");
        assert_eq!(data["report"]["live_rows"].as_i64(), Some(0));
        assert_eq!(data["report"]["staged_bytes"].as_i64(), Some(0));
        assert_eq!(data["report"]["payload_files"].as_i64(), Some(0));
        assert!(data["report"]["held_backups"]["count"].as_i64().is_some());
        assert!(data["report"]["open_file_handles"].as_i64().is_some());
        assert!(data["report"]["sqlite_free_pages"].as_i64().is_some());
        assert!(data["report"]["wal_bytes"].as_i64().is_some());
        assert!(
            data["report"]["sweep_checkpoint"].is_null()
                || data["report"]["sweep_checkpoint"].is_string()
        );
        assert_eq!(data["report"]["snapshots"].as_str(), Some("unknown"));
        assert_eq!(data["report"]["off_host_backups"].as_str(), Some("unknown"));

        // The CLI envelope never carries a subject, body or filesystem path.
        let text = completed.to_string();
        for marker in ["synthetic content", "synthetic status", "pilot"] {
            assert!(!text.contains(marker), "{marker} leaked: {text}");
        }

        // A random job ID is a uniform not-found with exit 3.
        let missing = run(
            &state,
            &[
                "job",
                "status",
                &Uuid::new_v4().to_string(),
                "--profile",
                "eng",
                "--json",
            ],
        );
        assert_eq!(missing.status.code(), Some(3));
        let value = envelope(&missing);
        assert_eq!(value["error"]["code"].as_str(), Some("not_found"));

        stop(&state, guard);
        let _ = get(server.address, "/v1/session", Some(&token));
    }
}
