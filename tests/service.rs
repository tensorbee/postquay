#![cfg(unix)]

use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    std::env::temp_dir().join(format!("pq-{}-{}", std::process::id(), &id[..8]))
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.args(args).env("POSTQUAY_HOME", home);
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home, args).output().expect("run postquay")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn start(home: &Path) -> Child {
    command(home, &["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service")
}

fn wait_ready(home: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let output = run(home, &["service", "status"]);
        let value = envelope(&output);
        if value["data"]["state"].as_str() == Some("running") {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready: {value}");
        }
        sleep(Duration::from_millis(25));
    }
}

fn wait_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("service did not exit");
        }
        sleep(Duration::from_millis(25));
    }
}

fn cleanup(home: &Path) {
    let _ = fs::remove_dir_all(home);
}

fn read_response(stream: &mut UnixStream) -> Value {
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).expect("read response");
    serde_json::from_slice(&buffer).expect("response envelope")
}

fn fake_service(
    home: &Path,
    response: impl Fn(&str) -> Value + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let listener = UnixListener::bind(home.join("service.sock")).expect("bind fake service");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = Vec::new();
        stream.read_to_end(&mut request).expect("read request");
        let request: Value = serde_json::from_slice(&request).expect("request JSON");
        let id = request["request_id"].as_str().expect("request id");
        stream
            .write_all(response(id).to_string().as_bytes())
            .expect("write response");
    })
}

#[test]
fn only_one_service_can_own_the_state_directory() {
    let home = home();
    let mut first = start(&home);
    wait_ready(&home);

    let second = run(&home, &["service", "start"]);
    assert!(!second.status.success());
    let value = envelope(&second);
    assert_eq!(value["ok"].as_bool(), Some(false));
    assert_eq!(
        value["error"]["code"].as_str(),
        Some("service_already_running")
    );

    let status = run(&home, &["service", "status"]);
    assert!(status.status.success());
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    assert_eq!(envelope(&stop)["data"]["state"].as_str(), Some("stopped"));
    wait_exit(&mut first);
    cleanup(&home);
}

#[test]
fn status_reports_running_details_and_stop_is_graceful() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);

    let status = run(&home, &["service", "status"]);
    assert!(status.status.success());
    let value = envelope(&status);
    assert_eq!(value["version"].as_u64(), Some(1));
    assert_eq!(value["ok"].as_bool(), Some(true));
    assert_eq!(value["data"]["state"].as_str(), Some("running"));
    assert!(value["data"]["pid"].as_u64().is_some());
    assert_eq!(value["data"]["schema_version"].as_u64(), Some(1));

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    assert_eq!(envelope(&stop)["data"]["state"].as_str(), Some("stopped"));
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn creates_owner_only_state_files() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);

    assert_eq!(
        fs::metadata(&home).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(home.join("service.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(home.join("service.sock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn status_and_stop_are_idempotent_when_stopped() {
    let home = home();
    let status = run(&home, &["service", "status"]);
    assert!(status.status.success());
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("stopped"));

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    assert_eq!(envelope(&stop)["data"]["state"].as_str(), Some("stopped"));
    cleanup(&home);
}

#[test]
fn malformed_and_wrong_protocol_requests_get_error_envelopes() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let socket = home.join("service.sock");

    let mut stream = UnixStream::connect(&socket).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(b"{not json").unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let response = read_response(&mut stream);
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));

    let request = json!({
        "version": 2,
        "request_id": Uuid::new_v4().to_string(),
        "command": "status",
    });
    let mut stream = UnixStream::connect(&socket).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(request.to_string().as_bytes()).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let response = read_response(&mut stream);
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert_eq!(
        response["error"]["code"].as_str(),
        Some("unsupported_protocol")
    );

    let status = run(&home, &["service", "status"]);
    assert!(status.status.success());
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn rejects_a_status_response_with_the_wrong_version() {
    let home = home();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let handle = fake_service(&home, |id| {
        json!({
            "version": 2,
            "ok": true,
            "request_id": id,
            "context": {"service": "local"},
            "data": {"state": "running"},
        })
    });

    let output = run(&home, &["service", "status"]);
    handle.join().unwrap();
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("protocol_error")
    );
    cleanup(&home);
}

#[test]
fn rejects_a_status_response_with_the_wrong_request_id() {
    let home = home();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let handle = fake_service(&home, |_| {
        json!({
            "version": 1,
            "ok": true,
            "request_id": Uuid::new_v4().to_string(),
            "context": {"service": "local"},
            "data": {"state": "running"},
        })
    });

    let output = run(&home, &["service", "status"]);
    handle.join().unwrap();
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("protocol_error")
    );
    cleanup(&home);
}

#[test]
fn restarts_after_abrupt_death_and_cleans_the_stale_socket() {
    let home = home();
    let mut first = start(&home);
    wait_ready(&home);
    first.kill().expect("kill service");
    let _ = first.wait();
    assert!(home.join("service.sock").exists());

    let mut second = start(&home);
    wait_ready(&home);
    let status = run(&home, &["service", "status"]);
    assert!(status.status.success());
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    wait_exit(&mut second);
    cleanup(&home);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn requires_an_absolute_xdg_state_home() {
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["service", "status"])
        .env_remove("POSTQUAY_HOME")
        .env("XDG_STATE_HOME", "relative")
        .output()
        .expect("run postquay");

    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_state_directory")
    );
}

#[test]
fn requires_an_absolute_home() {
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["service", "status"])
        .env_remove("POSTQUAY_HOME")
        .env_remove("XDG_STATE_HOME")
        .env("HOME", "relative")
        .output()
        .expect("run postquay");

    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_state_directory")
    );
}

#[test]
fn refuses_a_symlink_lock_file() {
    let home = home();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let target = home.join("target");
    fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, home.join("service.lock")).unwrap();

    let output = run(&home, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_state_directory")
    );
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    cleanup(&home);
}

#[test]
fn refuses_a_symlink_journal_file() {
    let home = home();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let target = home.join("target");
    fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, home.join("journal.sqlite")).unwrap();

    let output = run(&home, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_state_directory")
    );
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    cleanup(&home);
}

#[test]
fn refuses_an_insecure_state_directory() {
    let home = home();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();

    let output = run(&home, &["service", "start"]);
    assert!(!output.status.success());
    let value = envelope(&output);
    assert_eq!(
        value["error"]["code"].as_str(),
        Some("invalid_state_directory")
    );

    cleanup(&home);
}

#[test]
fn requires_an_absolute_postquay_home() {
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["service", "status"])
        .env("POSTQUAY_HOME", "relative")
        .output()
        .expect("run postquay");

    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_state_directory")
    );
}
