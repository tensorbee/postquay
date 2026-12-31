//! F-060 guide reproduction: a fresh local deployment with the real server and
//! the real client.
//!
//! The test starts one real `postquay serve` on a loopback port in a disposable
//! data directory and one real `postquay service start` in a disposable state
//! directory, creates a local channel, binds a workspace, starts and stops the
//! channel, and runs the client diagnostic. No identity provider, credential
//! store, remote channel, real Desktop share or network is contacted. Both
//! children are stopped by drop guards.
//!
//! The two-machine handover and retention-recovery paths are exercised by
//! `tests/exit_s09.rs` and `tests/exit_s08.rs`, each under the 120 s budget
//! (S9-R7). This test covers the fresh deployment part of the F-060
//! reproduction and stays Unix-only because the client service uses Unix
//! sockets in this drill; the production code still compiles for Windows.

#![cfg(unix)]

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_postquay")
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create dir");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(binary())
        .args(args)
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run postquay")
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

struct ChildGuard {
    child: Child,
    home: PathBuf,
    stop_command: bool,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if self.stop_command {
            let _ = Command::new(binary())
                .args(["service", "stop"])
                .env("POSTQUAY_HOME", &self.home)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn start_server(config: &Path) -> (ChildGuard, u16) {
    let mut guard = ChildGuard {
        child: Command::new(binary())
            .args(["serve", "--config"])
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn postquay serve"),
        home: PathBuf::new(),
        stop_command: false,
    };
    let stderr = guard.child.stderr.take().expect("server stderr");
    let (tx, rx) = std::sync::mpsc::channel::<u16>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let mut sent = false;
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if !sent && let Some(pos) = line.find("listen=") {
                let token = line[pos + "listen=".len()..]
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if let Ok(addr) = token.parse::<SocketAddr>() {
                    let _ = tx.send(addr.port());
                    sent = true;
                }
            }
            line.clear();
        }
    });
    let port = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("server did not report bound port");
    (guard, port)
}

fn wait_ready(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let livez = ureq::get(&format!("http://127.0.0.1:{port}/livez"))
            .call()
            .map(|response| response.status() == 200)
            .unwrap_or(false);
        let readyz = ureq::get(&format!("http://127.0.0.1:{port}/readyz"))
            .call()
            .map(|response| response.status() == 200)
            .unwrap_or(false);
        if livez && readyz {
            return;
        }
        if Instant::now() >= deadline {
            panic!("the local server did not become ready");
        }
        sleep(Duration::from_millis(25));
    }
}

fn start_client(home: &Path) -> ChildGuard {
    let child = Command::new(binary())
        .args(["service", "start"])
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn postquay service start");
    let guard = ChildGuard {
        child,
        home: home.to_path_buf(),
        stop_command: true,
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run(home, &["service", "status"]);
        if output.status.success() {
            let value = envelope(&output);
            if value["data"]["state"].as_str() == Some("running") {
                return guard;
            }
        }
        if Instant::now() >= deadline {
            panic!("the client service did not start");
        }
        sleep(Duration::from_millis(25));
    }
}

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn fresh_local_deployment_serve_and_client() {
    let started = Instant::now();
    let root = scratch::dir(format!(
        "pq-f060-repro-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _cleanup = TempRoot(root.clone());
    let data = root.join("data");
    let state = root.join("state");
    private_dir(&data);
    private_dir(&state);
    let config = root.join("server.toml");
    let text = format!(
        "public_origin = \"https://comms.example.invalid\"\n\n\
         [server]\n\
         listen = \"127.0.0.1:0\"\n\
         data_dir = \"{}\"\n\
         allow_non_loopback = false\n\
         shutdown_timeout_seconds = 30\n\
         log_level = \"info\"\n\n\
         [auth]\n\
         access_token_ttl_seconds = 900\n\
         refresh_token_ttl_seconds = 7776000\n\n\
         [lifecycle]\n\
         restore_window_seconds = 604800\n\
         legal_hold = false\n\
         retention_seconds = 0\n\
         second_approver = false\n",
        data.display()
    );
    fs::write(&config, text).expect("write server config");

    // Validate the configuration before starting, exactly as the guide says.
    let check = Command::new(binary())
        .args(["serve", "--config"])
        .arg(&config)
        .arg("--check-config")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run serve --check-config");
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let check_value = envelope(&check);
    assert_eq!(check_value["ok"].as_bool(), Some(true), "{check_value}");
    assert!(
        !data.join("server.sqlite3").exists(),
        "the read-only check must not create the database"
    );

    let (_server, port) = start_server(&config);
    wait_ready(port);

    let _client = start_client(&state);
    let created = ok(
        &state,
        &["channel", "create", "localdemo", "--agent", "infra"],
    );
    assert_eq!(created["data"]["channel"].as_str(), Some("localdemo"));
    assert_eq!(created["data"]["desired"].as_str(), Some("stopped"));
    let channel_id = created["data"]["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    assert!(!channel_id.is_empty());

    let bound = ok(
        &state,
        &[
            "bind",
            root.to_str().expect("utf-8 root"),
            "--channel",
            "localdemo",
            "--agent",
            "infra",
        ],
    );
    assert!(
        !bound["data"]["binding_id"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );

    let started_channel = ok(&state, &["channel", "start", "localdemo"]);
    assert_eq!(started_channel["data"]["desired"].as_str(), Some("running"));

    let list = ok(&state, &["channel", "list", "--all"]);
    let channels = list["data"]["channels"].as_array().expect("channels");
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0]["name"].as_str(), Some("localdemo"));
    assert_eq!(channels[0]["desired"].as_str(), Some("running"));
    assert_eq!(channels[0]["binding_count"].as_u64(), Some(1));
    assert_eq!(channels[0]["connection"].as_str(), Some("local"));

    let doctor = ok(&state, &["doctor", "--json"]);
    assert_eq!(doctor["data"]["ok"].as_bool(), Some(true), "{doctor}");
    assert_eq!(doctor["data"]["schema_version"].as_u64(), Some(25));
    assert_eq!(doctor["data"]["protocol_major"].as_u64(), Some(1));
    let checks = doctor["data"]["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 10);
    assert!(
        checks.iter().all(|check| check["status"] == "ok"),
        "{doctor}"
    );

    let stopped = ok(&state, &["channel", "stop", "localdemo"]);
    assert_eq!(stopped["data"]["desired"].as_str(), Some("stopped"));

    let service_stop = run(&state, &["service", "stop"]);
    assert_eq!(service_stop.status.code(), Some(0), "{service_stop:?}");

    assert!(
        started.elapsed() < Duration::from_secs(120),
        "the fresh-deployment reproduction must stay inside the 120 s budget"
    );
}
