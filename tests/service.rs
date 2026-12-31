#[path = "support/scratch.rs"]
mod scratch;

use serde_json::{Value, json};
use std::fs;
#[cfg(unix)]
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    scratch::dir(format!("pq-{}-{}", std::process::id(), &id[..8]))
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.args(args).env("POSTQUAY_HOME", home);
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home, args).output().expect("run postquay")
}

fn run_in(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    command(home, args)
        .current_dir(cwd)
        .output()
        .expect("run postquay")
}

fn run_stdin(home: &Path, cwd: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = command(home, args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn postquay");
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
    child.wait_with_output().expect("wait for postquay")
}

fn bind(home: &Path, path: &Path, channel: &str, agent: &str) -> String {
    let output = run(
        home,
        &[
            "bind",
            path.to_str().unwrap(),
            "--channel",
            channel,
            "--agent",
            agent,
        ],
    );
    assert!(
        output.status.success(),
        "bind failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    envelope(&output)["data"]["binding"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn session_args<'a>(binding: &'a str, args: &'a [&'a str]) -> Vec<&'a str> {
    let mut all = vec![
        "session",
        "launch",
        "--binding",
        binding,
        "--",
        env!("CARGO_BIN_EXE_postquay"),
    ];
    all.extend_from_slice(args);
    all
}

fn session_run_in(home: &Path, cwd: &Path, binding: &str, args: &[&str]) -> Output {
    run_in(home, cwd, &session_args(binding, args))
}

fn session_run_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    run_stdin(home, cwd, &session_args(binding, args), input)
}

fn git(cwd: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(cwd)
        // Not the signing key, hooks or repository of whoever runs the tests.
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_TEMPLATE_DIR")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

fn git_worktrees() -> (PathBuf, PathBuf, PathBuf) {
    let id = Uuid::new_v4().to_string();
    // Bindings store the canonical path; macOS temporary paths are symlinked.
    let base = scratch::dir(format!("pq-ws-{}-{}", std::process::id(), &id[..8]));
    fs::create_dir_all(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let repo = base.join("repo");
    let first = base.join("wt1");
    let second = base.join("wt2");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "user.name", "Postquay Test"]);
    fs::write(repo.join("README.md"), "synthetic\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "one",
            first.to_str().unwrap(),
        ],
    );
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "two",
            second.to_str().unwrap(),
        ],
    );
    (base, first, second)
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

struct ServiceGuard {
    child: Child,
}

impl ServiceGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl std::ops::Deref for ServiceGuard {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl std::ops::DerefMut for ServiceGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        let running = match self.child.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => true,
        };
        if running {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn start(home: &Path) -> ServiceGuard {
    ServiceGuard::new(
        command(home, &["service", "start"])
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
    let deadline = Instant::now() + Duration::from_secs(60);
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

#[cfg(unix)]
fn read_response(stream: &mut UnixStream) -> Value {
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).expect("read response");
    serde_json::from_slice(&buffer).expect("response envelope")
}

#[cfg(unix)]
fn raw_request(home: &Path, value: Value) -> Value {
    let mut stream = UnixStream::connect(home.join("service.sock")).unwrap();
    stream.write_all(value.to_string().as_bytes()).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    read_response(&mut stream)
}

#[cfg(unix)]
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
    assert_eq!(value["data"]["schema_version"].as_u64(), Some(26));

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    assert_eq!(envelope(&stop)["data"]["state"].as_str(), Some("stopped"));
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn history_apply_and_retrieve_are_local_ipc_commands_with_documented_exits() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);

    // An unknown preview ticket is stale, not an unsupported command.
    let output = run(
        &home,
        &[
            "history",
            "apply",
            "--preview",
            &Uuid::new_v4().to_string(),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(value["ok"].as_bool(), Some(false));
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();

    // A retrieve for an unknown channel is a missing context, not an
    // unsupported command.
    let output = run(
        &home,
        &[
            "history",
            "retrieve",
            "--channel",
            "pilot",
            "--thread",
            &Uuid::new_v4().to_string(),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("unknown_channel"));

    // Neither envelope says where this computer keeps its data.
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    assert!(!text.contains("journal.sqlite"), "{text}");
    assert!(!text.contains("/cache/"), "{text}");

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn service_guard_kills_a_running_daemon_on_drop() {
    let home = home();
    let guard = start(&home);
    wait_ready(&home);
    drop(guard);

    // The guard killed and waited for the daemon, releasing the state lock.
    let mut second = start(&home);
    wait_ready(&home);
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut second);
    cleanup(&home);
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
#[test]
fn login_ipc_contracts_reject_invalid_input_before_the_credential_store() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);

    let base = |command: &str| {
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": command,
        })
    };

    // Invalid profile names and origins are rejected before any store probe.
    let mut request = base("login_preflight");
    request["profile"] = json!("Bad_Name");
    request["origin"] = json!("https://comms.example.test");
    let response = raw_request(&home, request);
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_profile"));

    let mut request = base("login_preflight");
    request["profile"] = json!("engineering");
    request["origin"] = json!("http://comms.example.test");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("insecure_origin"));

    let mut request = base("login_preflight");
    request["profile"] = json!("engineering");
    request["origin"] = json!("comms.example.test");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_origin"));

    // A secret-bearing field is an unknown field and is refused.
    let mut request = base("login_preflight");
    request["profile"] = json!("engineering");
    request["origin"] = json!("https://comms.example.test");
    request["refresh_secret"] = json!("pqr_SYNTHETICSECRET");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));
    assert!(
        !response.to_string().contains("SYNTHETICSECRET"),
        "the response must not echo the secret: {response}"
    );

    // login_complete without a successful preflight is refused.
    let mut request = base("login_complete");
    request["profile"] = json!("engineering");
    request["origin"] = json!("https://comms.example.test");
    request["account"] = json!({"account_id": "00000000-0000-4000-8000-000000000001"});
    request["device"] = json!({
        "device_id": "00000000-0000-4000-8000-000000000002",
        "hostname_label": "synthetic-host",
    });
    request["refresh_secret"] = json!("pqr_SYNTHETICSECRET");
    request["access_token"] = json!("pqa_SYNTHETICACCESS");
    request["access_expires_at"] = json!("2026-01-01T00:15:00Z");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));
    assert!(!response.to_string().contains("SYNTHETICSECRET"));

    // An extra identity-token field is refused before the preflight check.
    let mut request = base("login_complete");
    request["profile"] = json!("engineering");
    request["origin"] = json!("https://comms.example.test");
    request["account"] = json!({"account_id": "00000000-0000-4000-8000-000000000001"});
    request["device"] = json!({
        "device_id": "00000000-0000-4000-8000-000000000002",
        "hostname_label": "synthetic-host",
    });
    request["refresh_secret"] = json!("pqr_SYNTHETICSECRET");
    request["access_token"] = json!("pqa_SYNTHETICACCESS");
    request["access_expires_at"] = json!("2026-01-01T00:15:00Z");
    request["id_token"] = json!("header.payload.signature");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));

    // A malformed account or device shape is refused.
    let mut request = base("login_complete");
    request["profile"] = json!("engineering");
    request["origin"] = json!("https://comms.example.test");
    request["account"] = json!({"account_id": "not-a-uuid"});
    request["device"] = json!({
        "device_id": "00000000-0000-4000-8000-000000000002",
        "hostname_label": "synthetic-host",
    });
    request["refresh_secret"] = json!("pqr_SYNTHETICSECRET");
    request["access_token"] = json!("pqa_SYNTHETICACCESS");
    request["access_expires_at"] = json!("2026-01-01T00:15:00Z");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));

    // profile_logout validates the name and the row before touching the store.
    let mut request = base("profile_logout");
    request["profile"] = json!("Bad_Name");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_profile"));

    let mut request = base("profile_logout");
    request["profile"] = json!("engineering");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_profile"));

    let mut request = base("profile_logout");
    request["profile"] = json!("engineering");
    request["refresh_secret"] = json!("pqr_SYNTHETICSECRET");
    let response = raw_request(&home, request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));
    assert!(!response.to_string().contains("SYNTHETICSECRET"));

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn unknown_bindings_and_inaccessible_directories_fail_closed() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);

    assert!(
        run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    assert!(
        run(&home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    let unknown_binding = Uuid::new_v4().to_string();
    let unknown = run(
        &home,
        &[
            "session",
            "launch",
            "--binding",
            &unknown_binding,
            "--",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "context",
            "--json",
        ],
    );
    assert!(!unknown.status.success());
    assert_eq!(unknown.status.code(), Some(3));
    assert_eq!(
        envelope(&unknown)["error"]["code"].as_str(),
        Some("unknown_binding")
    );

    let direct = run_in(&home, &home, &["agent", "context", "--json"]);
    assert!(!direct.status.success());
    assert_eq!(direct.status.code(), Some(5));
    assert_eq!(
        envelope(&direct)["error"]["code"].as_str(),
        Some("session_required")
    );

    let missing = home.join("does-not-exist");
    let inaccessible = run(
        &home,
        &[
            "bind",
            missing.to_str().unwrap(),
            "--channel",
            "cleanroom",
            "--agent",
            "infra",
        ],
    );
    assert!(!inaccessible.status.success());
    assert_eq!(inaccessible.status.code(), Some(2));
    assert_eq!(
        envelope(&inaccessible)["error"]["code"].as_str(),
        Some("invalid_path")
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[cfg(unix)]
#[test]
fn rejects_relative_and_non_directory_binding_paths() {
    let home = home();
    let (base, first, _) = git_worktrees();
    let mut child = start(&home);
    wait_ready(&home);

    assert!(
        run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );

    let relative_bind = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "bind",
            "path": "relative",
            "channel": "cleanroom",
            "agent": "infra",
        }),
    );
    assert_eq!(relative_bind["ok"].as_bool(), Some(false));
    assert_eq!(
        relative_bind["error"]["code"].as_str(),
        Some("invalid_path")
    );

    let file_bind = run(
        &home,
        &[
            "bind",
            first.join("README.md").to_str().unwrap(),
            "--channel",
            "cleanroom",
            "--agent",
            "infra",
        ],
    );
    assert!(!file_bind.status.success());
    assert_eq!(
        envelope(&file_bind)["error"]["code"].as_str(),
        Some("invalid_path")
    );

    let ambient_context = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "context",
            "cwd": first.to_str().unwrap(),
        }),
    );
    assert_eq!(ambient_context["ok"].as_bool(), Some(false));
    assert_eq!(
        ambient_context["error"]["code"].as_str(),
        Some("session_required")
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
    let _ = fs::remove_dir_all(base);
}

#[cfg(unix)]
#[test]
fn creates_channels_binds_agents_and_reports_context() {
    let home = home();
    let (base, first, second) = git_worktrees();
    let link = base.join("link");
    std::os::unix::fs::symlink(&first, &link).unwrap();
    let mut child = start(&home);
    wait_ready(&home);

    let create = run(
        &home,
        &["channel", "create", "cleanroom", "--agent", "infra"],
    );
    assert!(create.status.success());
    let value = envelope(&create);
    assert_eq!(value["data"]["channel"].as_str(), Some("cleanroom"));
    assert_eq!(value["data"]["generation"].as_u64(), Some(1));
    assert_eq!(value["data"]["desired"].as_str(), Some("stopped"));
    let channel_id = value["data"]["channel_id"].as_str().unwrap().to_owned();
    let infra_id = value["data"]["agent_id"].as_str().unwrap().to_owned();

    let bind_first = run(
        &home,
        &[
            "bind",
            link.to_str().unwrap(),
            "--channel",
            "cleanroom",
            "--agent",
            "infra",
        ],
    );
    assert!(bind_first.status.success());
    let value = envelope(&bind_first);
    let first_binding = value["data"]["binding"].as_str().unwrap().to_owned();
    assert_eq!(
        value["data"]["root"].as_str(),
        Some(first.to_str().unwrap())
    );
    assert_eq!(value["data"]["agent_id"].as_str(), Some(infra_id.as_str()));

    let repeat = run(
        &home,
        &[
            "bind",
            first.to_str().unwrap(),
            "--channel",
            "cleanroom",
            "--agent",
            "infra",
        ],
    );
    assert!(repeat.status.success());
    assert_eq!(
        envelope(&repeat)["data"]["binding"].as_str(),
        Some(first_binding.as_str())
    );

    let bind_second = run(
        &home,
        &[
            "bind",
            second.to_str().unwrap(),
            "--channel",
            "cleanroom",
            "--agent",
            "owner",
        ],
    );
    assert!(bind_second.status.success());
    let value = envelope(&bind_second);
    let owner_id = value["data"]["agent_id"].as_str().unwrap().to_owned();
    let second_binding = value["data"]["binding"].as_str().unwrap().to_owned();
    assert_ne!(owner_id, infra_id);

    let start = run(&home, &["channel", "start", "cleanroom"]);
    assert!(start.status.success());
    assert_eq!(
        envelope(&start)["data"]["desired"].as_str(),
        Some("running")
    );

    let context = session_run_in(
        &home,
        &first,
        &first_binding,
        &["agent", "context", "--json"],
    );
    assert!(context.status.success());
    let value = envelope(&context);
    assert_eq!(
        value["context"]["channel_id"].as_str(),
        Some(channel_id.as_str())
    );
    assert_eq!(value["context"]["channel"].as_str(), Some("cleanroom"));
    assert_eq!(value["context"]["generation"].as_u64(), Some(1));
    assert_eq!(value["context"]["agent"].as_str(), Some("infra"));
    assert_eq!(
        value["context"]["agent_id"].as_str(),
        Some(infra_id.as_str())
    );
    assert_eq!(
        value["context"]["binding"].as_str(),
        Some(first_binding.as_str())
    );
    assert_eq!(value["context"]["desired"].as_str(), Some("running"));
    assert!(value["context"]["session_id"].as_str().is_some());
    assert!(value["context"]["instance_id"].as_str().is_some());
    assert!(
        value["context"]["session_expires_in_seconds"]
            .as_u64()
            .is_some()
    );
    assert_eq!(value["context"]["actions"][0].as_str(), Some("context"));

    let context = session_run_in(
        &home,
        &second,
        &second_binding,
        &["agent", "context", "--json"],
    );
    assert!(context.status.success());
    let value = envelope(&context);
    assert_eq!(value["context"]["agent"].as_str(), Some("owner"));
    assert_eq!(
        value["context"]["agent_id"].as_str(),
        Some(owner_id.as_str())
    );
    assert_eq!(
        value["context"]["binding"].as_str(),
        Some(second_binding.as_str())
    );

    let override_request = json!({
        "version": 1,
        "request_id": Uuid::new_v4().to_string(),
        "command": "context",
        "cwd": first.to_str().unwrap(),
        "agent": "owner",
    });
    let mut stream = UnixStream::connect(home.join("service.sock")).unwrap();
    stream
        .write_all(override_request.to_string().as_bytes())
        .unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let response = read_response(&mut stream);
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert_eq!(response["error"]["code"].as_str(), Some("session_required"));

    let stop = run(&home, &["channel", "stop", "cleanroom"]);
    assert!(stop.status.success());
    let context = session_run_in(
        &home,
        &first,
        &first_binding,
        &["agent", "context", "--json"],
    );
    assert!(!context.status.success());
    assert_eq!(
        envelope(&context)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    let service_stop = run(&home, &["service", "stop"]);
    assert!(service_stop.status.success());
    wait_exit(&mut child);
    cleanup(&home);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn nested_stopped_binding_does_not_fall_back_after_restart() {
    let home = home();
    let (base, first, _) = git_worktrees();
    let nested = first.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let mut child = start(&home);
    wait_ready(&home);

    assert!(
        run(&home, &["channel", "create", "outer", "--agent", "infra"])
            .status
            .success()
    );
    let outer_binding = bind(&home, &first, "outer", "infra");
    assert!(run(&home, &["channel", "start", "outer"]).status.success());

    assert!(
        run(
            &home,
            &["channel", "create", "inner", "--agent", "reviewer"]
        )
        .status
        .success()
    );
    let inner_binding = bind(&home, &nested, "inner", "reviewer");

    let context = session_run_in(
        &home,
        &nested,
        &inner_binding,
        &["agent", "context", "--json"],
    );
    assert!(!context.status.success());
    assert_eq!(
        envelope(&context)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    let context = session_run_in(
        &home,
        &first,
        &outer_binding,
        &["agent", "context", "--json"],
    );
    assert!(context.status.success());
    assert_eq!(
        envelope(&context)["context"]["channel"].as_str(),
        Some("outer")
    );

    assert!(run(&home, &["channel", "start", "inner"]).status.success());
    let context = session_run_in(
        &home,
        &nested,
        &inner_binding,
        &["agent", "context", "--json"],
    );
    assert!(context.status.success());
    assert_eq!(
        envelope(&context)["context"]["channel"].as_str(),
        Some("inner")
    );

    assert!(run(&home, &["channel", "stop", "inner"]).status.success());

    let service_stop = run(&home, &["service", "stop"]);
    assert!(service_stop.status.success());
    wait_exit(&mut child);

    let mut child = start(&home);
    wait_ready(&home);
    let context = session_run_in(
        &home,
        &nested,
        &inner_binding,
        &["agent", "context", "--json"],
    );
    assert!(!context.status.success());
    assert_eq!(
        envelope(&context)["error"]["code"].as_str(),
        Some("channel_stopped")
    );
    let context = session_run_in(
        &home,
        &first,
        &outer_binding,
        &["agent", "context", "--json"],
    );
    assert!(context.status.success());
    assert_eq!(
        envelope(&context)["context"]["channel"].as_str(),
        Some("outer")
    );

    let service_stop = run(&home, &["service", "stop"]);
    assert!(service_stop.status.success());
    wait_exit(&mut child);
    cleanup(&home);
    let _ = fs::remove_dir_all(base);
}

#[cfg(unix)]
#[test]
fn explicit_binding_disambiguates_ties_at_the_same_root() {
    let home = home();
    let (base, first, _) = git_worktrees();
    let mut child = start(&home);
    wait_ready(&home);

    assert!(
        run(&home, &["channel", "create", "one", "--agent", "alpha"])
            .status
            .success()
    );
    let one_binding = bind(&home, &first, "one", "alpha");
    assert!(run(&home, &["channel", "start", "one"]).status.success());

    assert!(
        run(&home, &["channel", "create", "two", "--agent", "beta"])
            .status
            .success()
    );
    let two_binding = bind(&home, &first, "two", "beta");
    assert!(run(&home, &["channel", "start", "two"]).status.success());

    let context = session_run_in(&home, &first, &one_binding, &["agent", "context", "--json"]);
    assert!(context.status.success());
    assert_eq!(
        envelope(&context)["context"]["channel"].as_str(),
        Some("one")
    );

    let context = session_run_in(&home, &first, &two_binding, &["agent", "context", "--json"]);
    assert!(context.status.success());
    assert_eq!(
        envelope(&context)["context"]["channel"].as_str(),
        Some("two")
    );

    let ambient = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "context",
            "cwd": first.to_str().unwrap(),
        }),
    );
    assert_eq!(ambient["ok"].as_bool(), Some(false));
    assert_eq!(ambient["error"]["code"].as_str(), Some("session_required"));

    let service_stop = run(&home, &["service", "stop"]);
    assert!(service_stop.status.success());
    wait_exit(&mut child);
    cleanup(&home);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn resolves_a_local_thread_only_for_the_requester_and_surfaces_the_derived_state() {
    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            cleanup(&self.0);
        }
    }
    let home = home();
    let _home_guard = CleanupDir(home.clone());
    let (base, first, second) = git_worktrees();
    let _base_guard = CleanupDir(base);
    let mut child = start(&home);
    wait_ready(&home);

    assert!(
        run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let infra_binding = bind(&home, &first, "cleanroom", "infra");
    let owner_binding = bind(&home, &second, "cleanroom", "owner");
    assert!(
        run(&home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    let send = |binding: &str, cwd: &Path, payload: &Value| {
        session_run_stdin(
            &home,
            cwd,
            binding,
            &["agent", "send", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    };
    let reply = |binding: &str, cwd: &Path, payload: &Value| {
        session_run_stdin(
            &home,
            cwd,
            binding,
            &["agent", "reply", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    };
    let resolve = |binding: &str, cwd: &Path, payload: &Value| {
        session_run_stdin(
            &home,
            cwd,
            binding,
            &["agent", "resolve", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    };

    let question = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "question",
        "subject": "Confirm the staging window",
        "body": "Is Friday approved?",
    });
    let output = send(&infra_binding, &first, &question);
    assert!(output.status.success());
    let value = envelope(&output);
    let root_id = value["data"]["message_id"].as_str().unwrap().to_owned();
    let thread_id = value["data"]["thread_id"].as_str().unwrap().to_owned();

    // The requester cannot acknowledge or answer its own question.
    let own_ack = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": root_id,
        "kind": "ack",
        "body": "",
    });
    let output = reply(&infra_binding, &first, &own_ack);
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("not_requester")
    );

    let ack = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": root_id,
        "kind": "ack",
        "body": "On it.",
    });
    let output = reply(&owner_binding, &second, &ack);
    assert!(output.status.success());
    let ack_id = envelope(&output)["data"]["message_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Never acknowledge an acknowledgement.
    let ack_loop = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": ack_id,
        "kind": "ack",
        "body": "",
    });
    let output = reply(&owner_binding, &second, &ack_loop);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_parent")
    );

    let answer = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": root_id,
        "kind": "answer",
        "body": "Friday is approved.",
    });
    let output = reply(&owner_binding, &second, &answer);
    assert!(output.status.success());
    let answer_id = envelope(&output)["data"]["message_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Only the requester resolves, and only after an answer.
    let owner_resolve = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": answer_id,
        "body": "not mine",
    });
    let output = resolve(&owner_binding, &second, &owner_resolve);
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("not_requester")
    );

    let resolution = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": answer_id,
        "body": "Approved.",
    });
    let output = resolve(&infra_binding, &first, &resolution);
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["kind"].as_str(), Some("resolution"));
    assert_eq!(
        value["data"]["thread_id"].as_str(),
        Some(thread_id.as_str())
    );

    // Resolved is terminal.
    let after = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": answer_id,
        "kind": "status",
        "subject": "open",
        "body": "",
    });
    let output = reply(&owner_binding, &second, &after);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("thread_resolved")
    );

    // Both participants read the same derived state and requester.
    for (binding, cwd) in [(&owner_binding, &second), (&infra_binding, &first)] {
        let output = session_run_in(&home, cwd, binding, &["agent", "inbox", "--json"]);
        assert!(output.status.success());
        let value = envelope(&output);
        assert_eq!(
            value["data"]["messages"][0]["thread_state"].as_str(),
            Some("resolved")
        );
        assert_eq!(
            value["data"]["messages"][0]["requester"]["agent"].as_str(),
            Some("infra")
        );
    }
    let output = session_run_in(
        &home,
        &second,
        &owner_binding,
        &["agent", "thread", &thread_id, "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["state"].as_str(), Some("resolved"));
    assert_eq!(value["data"]["resolved_by"].as_str(), Some("infra"));
    assert_eq!(
        value["data"]["messages"][0]["kind"].as_str(),
        Some("question")
    );
    assert_eq!(value["data"]["messages"][1]["kind"].as_str(), Some("ack"));
    assert_eq!(
        value["data"]["messages"][2]["kind"].as_str(),
        Some("answer")
    );
    assert_eq!(
        value["data"]["messages"][3]["kind"].as_str(),
        Some("resolution")
    );
    assert!(
        value["data"]["messages"][0]["requester_agent_id"]
            .as_str()
            .is_some_and(|agent| !agent.is_empty())
    );

    child.kill().expect("kill the service");
    wait_exit(&mut child);
}

#[test]
fn publishes_questions_and_answers_with_scoped_receipts_and_replay() {
    let home = home();
    let (base, first, second) = git_worktrees();
    let observer = base.join("observer");
    let third = base.join("third");
    fs::create_dir_all(&observer).unwrap();
    fs::create_dir_all(&third).unwrap();
    let mut child = start(&home);
    wait_ready(&home);

    assert!(
        run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let infra_binding = bind(&home, &first, "cleanroom", "infra");
    let owner_binding = bind(&home, &second, "cleanroom", "owner");
    let observer_binding = bind(&home, &observer, "cleanroom", "observer");
    assert!(
        run(&home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    assert!(
        run(&home, &["channel", "create", "payroll", "--agent", "clerk"])
            .status
            .success()
    );
    let clerk_binding = bind(&home, &third, "payroll", "clerk");

    let send = |binding: &str, cwd: &Path, payload: &Value| {
        session_run_stdin(
            &home,
            cwd,
            binding,
            &["agent", "send", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    };
    let reply = |binding: &str, cwd: &Path, payload: &Value| {
        session_run_stdin(
            &home,
            cwd,
            binding,
            &["agent", "reply", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    };

    let operation_id = Uuid::new_v4().to_string();
    let question = json!({
        "operation_id": operation_id,
        "to": "owner",
        "kind": "question",
        "subject": "Confirm the staging window",
        "body": "The dry run passed. Is Friday approved?",
        "requires_response": true,
    });
    assert!(send(&infra_binding, &first, &question).status.success());
    child.kill().expect("kill the service after losing stdout");
    wait_exit(&mut child);

    let mut child = start(&home);
    wait_ready(&home);

    let output = session_run_in(
        &home,
        &first,
        &infra_binding,
        &["agent", "receipt", &operation_id, "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["context"]["channel"].as_str(), Some("cleanroom"));
    assert!(
        value["context"]["binding"]
            .as_str()
            .is_some_and(|binding| !binding.is_empty())
    );
    let message_id = value["data"]["message_id"].as_str().unwrap().to_owned();
    let thread_id = value["data"]["thread_id"].as_str().unwrap().to_owned();
    assert_eq!(
        value["data"]["operation_id"].as_str(),
        Some(operation_id.as_str())
    );
    assert_eq!(value["data"]["kind"].as_str(), Some("question"));
    assert_eq!(value["data"]["state"].as_str(), Some("accepted"));
    assert_eq!(value["data"]["generation"].as_u64(), Some(1));
    assert_eq!(message_id, thread_id);

    let output = session_run_in(
        &home,
        &second,
        &owner_binding,
        &["agent", "inbox", "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["count"].as_u64(), Some(1));
    assert_eq!(
        value["data"]["messages"][0]["message_id"].as_str(),
        Some(message_id.as_str())
    );
    assert_eq!(
        value["data"]["messages"][0]["sender"].as_str(),
        Some("infra")
    );
    assert_eq!(value["context"]["channel"].as_str(), Some("cleanroom"));

    let output = session_run_in(&home, &third, &clerk_binding, &["agent", "inbox", "--json"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    let output = session_run_in(&home, &first, &infra_binding, &["agent", "inbox", "--json"]);
    assert!(output.status.success());
    assert_eq!(envelope(&output)["data"]["count"].as_u64(), Some(0));

    let output = session_run_in(
        &home,
        &second,
        &owner_binding,
        &["agent", "thread", &thread_id, "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["count"].as_u64(), Some(1));
    assert_eq!(value["data"]["messages"][0]["parent_id"].as_str(), None);

    let output = session_run_in(
        &home,
        &observer,
        &observer_binding,
        &["agent", "thread", &thread_id, "--json"],
    );
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unknown_thread")
    );

    let reply_operation = Uuid::new_v4().to_string();
    let answer = json!({
        "operation_id": reply_operation,
        "parent_id": message_id,
        "kind": "answer",
        "body": "Friday is approved.",
        "requires_response": false,
    });
    let output = reply(&owner_binding, &second, &answer);
    assert!(output.status.success());
    let value = envelope(&output);
    let answer_id = value["data"]["message_id"].as_str().unwrap().to_owned();
    assert_ne!(answer_id, message_id);
    assert_eq!(
        value["data"]["thread_id"].as_str(),
        Some(thread_id.as_str())
    );
    assert_eq!(
        value["data"]["parent_id"].as_str(),
        Some(message_id.as_str())
    );
    assert_eq!(value["data"]["kind"].as_str(), Some("answer"));

    let output = session_run_in(
        &home,
        &first,
        &infra_binding,
        &["agent", "thread", &thread_id, "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["count"].as_u64(), Some(2));
    assert_eq!(
        value["data"]["messages"][0]["message_id"].as_str(),
        Some(message_id.as_str())
    );
    assert_eq!(
        value["data"]["messages"][1]["message_id"].as_str(),
        Some(answer_id.as_str())
    );
    assert_eq!(
        value["data"]["messages"][1]["parent_id"].as_str(),
        Some(message_id.as_str())
    );

    let output = session_run_in(
        &home,
        &first,
        &infra_binding,
        &["agent", "receipt", &operation_id, "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["state"].as_str(), Some("accepted"));
    assert_eq!(
        value["data"]["message_id"].as_str(),
        Some(message_id.as_str())
    );

    let output = session_run_in(
        &home,
        &second,
        &owner_binding,
        &["agent", "receipt", &operation_id, "--json"],
    );
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unknown_receipt")
    );

    let output = send(&infra_binding, &first, &question);
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(
        value["data"]["message_id"].as_str(),
        Some(message_id.as_str())
    );
    assert_eq!(
        value["data"]["thread_id"].as_str(),
        Some(thread_id.as_str())
    );

    let changed = json!({
        "operation_id": operation_id,
        "to": "owner",
        "kind": "question",
        "subject": "Confirm the staging window",
        "body": "Changed content.",
        "requires_response": true,
    });
    let output = send(&infra_binding, &first, &changed);
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(6));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("operation_conflict")
    );

    let override_field = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "question",
        "body": "hello",
        "agent": "owner",
    });
    let output = send(&infra_binding, &first, &override_field);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("reserved_field")
    );

    let wrong_kind = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "answer",
        "body": "hello",
    });
    let output = send(&infra_binding, &first, &wrong_kind);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_payload")
    );

    let unknown_recipient = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "nobody",
        "kind": "question",
        "body": "hello",
    });
    let output = send(&infra_binding, &first, &unknown_recipient);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unknown_recipient")
    );

    let invalid_parent = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": Uuid::new_v4().to_string(),
        "kind": "answer",
        "body": "hello",
    });
    let output = reply(&owner_binding, &second, &invalid_parent);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_parent")
    );

    let stopped_send = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "clerk",
        "kind": "question",
        "body": "payroll?",
    });
    let output = send(&clerk_binding, &third, &stopped_send);
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );
    let output = session_run_in(&home, &third, &clerk_binding, &["agent", "inbox", "--json"]);
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    assert!(
        run(&home, &["channel", "stop", "cleanroom"])
            .status
            .success()
    );
    let output = send(&infra_binding, &first, &question);
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );
    let output = session_run_in(
        &home,
        &second,
        &owner_binding,
        &["agent", "thread", &thread_id, "--json"],
    );
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);

    let mut child = start(&home);
    wait_ready(&home);
    assert!(
        run(&home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    let output = session_run_in(
        &home,
        &first,
        &infra_binding,
        &["agent", "receipt", &operation_id, "--json"],
    );
    assert!(output.status.success());
    assert_eq!(
        envelope(&output)["data"]["message_id"].as_str(),
        Some(message_id.as_str())
    );

    let output = session_run_in(
        &home,
        &first,
        &infra_binding,
        &["agent", "thread", &thread_id, "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["count"].as_u64(), Some(2));
    assert_eq!(
        value["data"]["thread_id"].as_str(),
        Some(thread_id.as_str())
    );

    let output = send(&infra_binding, &first, &question);
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(
        value["data"]["message_id"].as_str(),
        Some(message_id.as_str())
    );
    assert_eq!(
        value["data"]["thread_id"].as_str(),
        Some(thread_id.as_str())
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn delivers_responses_larger_than_4096_without_truncation() {
    let home = home();
    let (base, first, second) = git_worktrees();
    let mut child = start(&home);
    wait_ready(&home);

    assert!(
        run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let infra_binding = bind(&home, &first, "cleanroom", "infra");
    bind(&home, &second, "cleanroom", "owner");
    assert!(
        run(&home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    let body = "x".repeat(8_000);
    let payload = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "question",
        "subject": "Large synthetic body",
        "body": body,
        "requires_response": true,
    });
    let output = session_run_stdin(
        &home,
        &first,
        &infra_binding,
        &["agent", "send", "--stdin", "--json"],
        payload.to_string().as_bytes(),
    );
    assert!(
        output.status.success(),
        "{:?} {} {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = envelope(&output);
    let thread_id = value["data"]["thread_id"].as_str().unwrap().to_owned();

    let output = session_run_in(
        &home,
        &first,
        &infra_binding,
        &["agent", "thread", &thread_id, "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert!(output.stdout.len() > 4096);
    assert_eq!(
        value["data"]["messages"][0]["body"].as_str(),
        Some(body.as_str())
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn handles_unicode_state_paths() {
    let id = Uuid::new_v4().to_string();
    let home = scratch::dir(format!("pq-{}-café-日本-{}", std::process::id(), &id[..8]));
    assert!(!home.exists());
    let mut child = start(&home);
    wait_ready(&home);
    let status = run(&home, &["service", "status"]);
    assert!(status.status.success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn handles_long_state_paths() {
    let id = Uuid::new_v4().to_string();
    let long = "x".repeat(140);
    let home = scratch::dir(format!("pq-long-{}-{}", &id[..8], long));
    assert!(!home.exists());
    let mut child = start(&home);
    wait_ready(&home);
    assert!(run(&home, &["service", "status"]).status.success());
    #[cfg(unix)]
    assert!(!home.join("service.sock").exists());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);

    let mut child = start(&home);
    wait_ready(&home);
    assert!(run(&home, &["service", "status"]).status.success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[cfg(unix)]
#[test]
fn refuses_a_conflicting_endpoint_file() {
    let home = home();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(home.join("service.sock"), "not a socket").unwrap();

    let output = run(&home, &["service", "start"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        fs::read_to_string(home.join("service.sock")).unwrap(),
        "not a socket"
    );
    cleanup(&home);
}

#[test]
fn restarts_after_abrupt_death_and_replaces_the_endpoint() {
    let home = home();
    let mut first = start(&home);
    wait_ready(&home);
    first.kill().expect("kill service");
    let _ = first.wait();
    #[cfg(unix)]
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

/// "Stopped" is answered while the process still ends. A script that starts the
/// service right after that must not be told that another one runs.
#[test]
fn a_start_right_after_a_stop_waits_for_the_old_one() {
    let home = home();
    let mut guard = start(&home);
    wait_ready(&home);
    for _ in 0..4 {
        assert!(run(&home, &["service", "stop"]).status.success());
        let next = start(&home);
        wait_exit(&mut guard);
        guard = next;
        wait_ready(&home);
    }
    // One that runs is not waited for.
    let second = run(&home, &["service", "start"]);
    let error = envelope(&second)["error"]["code"].clone();
    assert_eq!(error, "service_already_running");
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut guard);
    cleanup(&home);
}

#[test]
fn repeated_status_queries_and_restart_keep_serving() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);

    for _ in 0..3 {
        let status = run(&home, &["service", "status"]);
        assert!(status.status.success());
        assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));
    }

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);

    let mut child = start(&home);
    wait_ready(&home);
    for _ in 0..2 {
        let status = run(&home, &["service", "status"]);
        assert!(status.status.success());
        assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));
    }

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[cfg(not(target_os = "macos"))]
#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
#[test]
fn history_preview_ipc_validates_before_any_preview() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    assert!(
        run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );

    let mut answers = Vec::new();
    let mut ask = |request: Value| {
        let response = raw_request(&home, request);
        answers.push(response.to_string());
        response
    };
    let base = || {
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "history_preview",
        })
    };

    // A local scope on a local-only channel has no recoverable copy, so it is
    // refused rather than offering a destructive trim.
    let mut request = base();
    request["channel"] = json!("cleanroom");
    request["scope"] = json!("local");
    request["older_than_seconds"] = json!(7_776_000);
    let response = ask(request);
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert_eq!(response["error"]["code"].as_str(), Some("unsupported"));

    // Unknown scope, both time selectors, and server scope without a profile
    // are invalid requests, never a preview.
    let mut request = base();
    request["channel"] = json!("cleanroom");
    request["scope"] = json!("everywhere");
    request["older_than_seconds"] = json!(7_776_000);
    let response = ask(request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));

    let mut request = base();
    request["channel"] = json!("cleanroom");
    request["scope"] = json!("local");
    request["before"] = json!("2026-01-01T00:00:00Z");
    request["older_than_seconds"] = json!(7_776_000);
    let response = ask(request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));

    let mut request = base();
    request["channel"] = json!("cleanroom");
    request["scope"] = json!("server");
    request["older_than_seconds"] = json!(7_776_000);
    let response = ask(request);
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));

    // An unknown channel is refused by name, not by the engine.
    let mut request = base();
    request["channel"] = json!("absent");
    request["scope"] = json!("local");
    request["older_than_seconds"] = json!(7_776_000);
    let response = ask(request);
    assert_eq!(response["error"]["code"].as_str(), Some("unknown_channel"));

    // No refusal repeats the names of the channel or its agent.
    for answer in &answers {
        for marker in ["cleanroom", "infra"] {
            assert!(!answer.contains(marker), "{marker}: {answer}");
        }
    }
    assert_eq!(answers.len(), 5);

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[cfg(unix)]
#[test]
fn pending_waits_are_bounded_and_report_service_busy() {
    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            cleanup(&self.0);
        }
    }
    let home = home();
    let _home_guard = CleanupDir(home.clone());
    let (base, first, _second) = git_worktrees();
    let _base_guard = CleanupDir(base);
    let mut child = start(&home);
    wait_ready(&home);
    assert!(
        run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let binding = bind(&home, &first, "cleanroom", "infra");
    assert!(
        run(&home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    // Eight waits occupy every pending slot, longer than this test needs.
    struct WaitsGuard(Vec<Child>);
    impl Drop for WaitsGuard {
        fn drop(&mut self) {
            for wait in &mut self.0 {
                let _ = wait.kill();
                let _ = wait.wait();
            }
        }
    }
    let long_wait = || {
        command(
            &home,
            &session_args(&binding, &["agent", "wait", "--timeout", "120", "--json"]),
        )
        .current_dir(&first)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wait")
    };
    let mut waits = WaitsGuard((0..8).map(|_| long_wait()).collect());

    // Until all of them are there, the ninth finds a place and times out.
    let deadline = Instant::now() + Duration::from_secs(90);
    let ninth = loop {
        let ninth = command(
            &home,
            &session_args(&binding, &["agent", "wait", "--timeout", "1", "--json"]),
        )
        .current_dir(&first)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run the ninth wait");
        if !ninth.status.success() || Instant::now() >= deadline {
            break ninth;
        }
        // The ninth may have taken the place of one of them, which then ended.
        for wait in &mut waits.0 {
            if wait.try_wait().expect("wait status").is_some() {
                *wait = long_wait();
            }
        }
    };
    assert_eq!(
        ninth.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&ninth.stdout)
    );
    assert_eq!(
        envelope(&ninth)["error"]["code"].as_str(),
        Some("service_busy")
    );

    drop(waits);
    child.kill().expect("kill the service");
    wait_exit(&mut child);
}

/// F-051: the delivery stages are committed with the message and the
/// supervisor's report is applied by the service thread. A fixed synthetic
/// launcher exits immediately, so no real host is started.
#[cfg(unix)]
#[test]
fn local_delivery_records_stages_and_the_supervisor_reports_an_outcome() {
    use std::os::unix::fs::PermissionsExt;

    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    assert!(
        run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let infra_ws = home.join("infra-ws");
    let owner_ws = home.join("owner-ws");
    fs::create_dir_all(&infra_ws).unwrap();
    fs::create_dir_all(&owner_ws).unwrap();
    let infra_binding = bind(&home, &infra_ws, "cleanroom", "infra");
    let owner_binding = bind(&home, &owner_ws, "cleanroom", "owner");
    assert!(
        run(&home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    let payload = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "question",
        "subject": "Synthetic wake",
        "body": "Synthetic wake body.",
    });
    let sent = session_run_stdin(
        &home,
        &infra_ws,
        &infra_binding,
        &["agent", "send", "--stdin", "--json"],
        payload.to_string().as_bytes(),
    );
    let sent_value = envelope(&sent);
    assert!(sent.status.success(), "send failed: {sent_value}");
    let first_message = sent_value["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();

    let database = home.join("journal.sqlite");
    let connection = open_db(&database);
    let (received, notified, requested): (Option<String>, Option<String>, Option<String>) =
        connection
            .query_row(
                "SELECT received_at, notified_at, wake_requested_at FROM wake_records
                 WHERE binding_id = ?1 AND message_id = ?2",
                rusqlite::params![&owner_binding, &first_message],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("delivery row");
    assert!(received.is_some(), "received is committed with the message");
    assert!(
        notified.is_some(),
        "a running channel records the local notification"
    );
    assert!(
        requested.is_none(),
        "the local default requests no host wake"
    );
    drop(connection);

    let launcher_dir = home.join("launcher");
    fs::create_dir_all(&launcher_dir).unwrap();
    let launcher = launcher_dir.join("launcher.sh");
    fs::write(&launcher, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let configured = run(
        &home,
        &[
            "wake",
            "configure",
            "--binding",
            &owner_binding,
            "--enable",
            "--host",
            "codex",
            "--launcher",
            launcher.to_str().unwrap(),
            "--yes",
            "--json",
        ],
    );
    let configured_value = envelope(&configured);
    assert!(
        configured.status.success(),
        "configure failed: {configured_value}"
    );
    assert_eq!(configured_value["data"]["enabled"].as_bool(), Some(true));

    let payload = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "question",
        "subject": "Synthetic wake two",
        "body": "Synthetic wake body two.",
    });
    let sent = session_run_stdin(
        &home,
        &infra_ws,
        &infra_binding,
        &["agent", "send", "--stdin", "--json"],
        payload.to_string().as_bytes(),
    );
    let sent_value = envelope(&sent);
    assert!(sent.status.success(), "send failed: {sent_value}");
    let second_message = sent_value["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let connection = open_db(&database);
        let outcome: Option<String> = connection
            .query_row(
                "SELECT wake_outcome FROM wake_records
                 WHERE binding_id = ?1 AND message_id = ?2",
                rusqlite::params![&owner_binding, &second_message],
                |row| row.get(0),
            )
            .expect("wake row");
        if outcome.as_deref() == Some("launched") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the supervisor report was not applied: {outcome:?}"
        );
        sleep(Duration::from_millis(25));
    }

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn a_legacy_role_lock_is_held_while_running_and_released_on_stop() {
    let first = home();
    let second = home();
    for home in [&first, &second] {
        fs::create_dir_all(home).expect("home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(home, fs::Permissions::from_mode(0o700)).expect("chmod");
        }
    }
    let share = first.join("share");
    fs::create_dir_all(share.join("OWNER")).expect("owner");
    fs::create_dir_all(share.join("INFRA")).expect("infra");
    fs::write(
        share.join("channel.json"),
        json!({
            "protocol_version": 1,
            "channel_id": "11111111-1111-4111-8111-111111111111",
            "roles": ["OWNER", "INFRA"],
            "poll_interval_ms": 250,
            "created_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string(),
    )
    .expect("channel");

    let guard_first = start(&first);
    wait_ready(&first);
    let guard_second = start(&second);
    wait_ready(&second);
    for home in [&first, &second] {
        let created = run(
            home,
            &["channel", "create", "cleanroom", "--agent", "owner"],
        );
        assert!(
            created.status.success(),
            "{}",
            String::from_utf8_lossy(&created.stdout)
        );
    }

    let attach = |home: &Path| {
        run(
            home,
            &[
                "legacy",
                "attach",
                "--share",
                share.to_str().expect("share"),
                "--role",
                "OWNER",
                "--channel",
                "cleanroom",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--json",
            ],
        )
    };
    let attached = attach(&first);
    assert!(
        attached.status.success(),
        "{}",
        String::from_utf8_lossy(&attached.stdout)
    );
    let started = run(&first, &["channel", "start", "cleanroom"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stdout)
    );

    // Attach is read-only (S10-R10): the second home records the same binding,
    // but starting it must refuse while the first adapter holds the role lock.
    let attached_second = attach(&second);
    assert!(
        attached_second.status.success(),
        "{}",
        String::from_utf8_lossy(&attached_second.stdout)
    );
    let locked = run(&second, &["channel", "start", "cleanroom"]);
    assert_eq!(locked.status.code(), Some(6));
    assert_eq!(
        envelope(&locked)["error"]["code"].as_str(),
        Some("legacy_writer_conflict")
    );

    // A stop releases the OS lock, so the second home can start its adapter.
    let stopped = run(&first, &["channel", "stop", "cleanroom"]);
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stdout)
    );
    let started_second = run(&second, &["channel", "start", "cleanroom"]);
    assert!(
        started_second.status.success(),
        "{}",
        String::from_utf8_lossy(&started_second.stdout)
    );
    let stopped_second = run(&second, &["channel", "stop", "cleanroom"]);
    assert!(
        stopped_second.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped_second.stdout)
    );

    drop(guard_first);
    drop(guard_second);
    cleanup(&first);
    cleanup(&second);
}

#[allow(dead_code)]
fn open_db(path: impl AsRef<std::path::Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}
