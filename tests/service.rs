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
        .expect("write stdin");
    child.wait_with_output().expect("wait for postquay")
}

fn git(cwd: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

fn git_worktrees() -> (PathBuf, PathBuf, PathBuf) {
    let id = Uuid::new_v4().to_string();
    let base = std::env::temp_dir().join(format!("pq-ws-{}-{}", std::process::id(), &id[..8]));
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
    assert_eq!(value["data"]["schema_version"].as_u64(), Some(1));

    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    assert_eq!(envelope(&stop)["data"]["state"].as_str(), Some("stopped"));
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

#[test]
fn unknown_and_inaccessible_directories_do_not_resolve_context() {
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

    let unknown = run_in(&home, &home, &["agent", "context", "--json"]);
    assert!(!unknown.status.success());
    assert_eq!(unknown.status.code(), Some(3));
    assert_eq!(
        envelope(&unknown)["error"]["code"].as_str(),
        Some("missing_context")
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
fn rejects_relative_and_non_directory_paths() {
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

    let relative_context = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "context",
            "cwd": ".",
        }),
    );
    assert_eq!(relative_context["ok"].as_bool(), Some(false));
    assert_eq!(
        relative_context["error"]["code"].as_str(),
        Some("invalid_path")
    );

    let file_context = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "context",
            "cwd": first.join("README.md").to_str().unwrap(),
        }),
    );
    assert_eq!(file_context["ok"].as_bool(), Some(false));
    assert_eq!(file_context["error"]["code"].as_str(), Some("invalid_path"));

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

    let context = run_in(&home, &first, &["agent", "context", "--json"]);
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

    let context = run_in(&home, &second, &["agent", "context", "--json"]);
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
    assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));

    let stop = run(&home, &["channel", "stop", "cleanroom"]);
    assert!(stop.status.success());
    let context = run_in(&home, &first, &["agent", "context", "--json"]);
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
    assert!(
        run(
            &home,
            &[
                "bind",
                first.to_str().unwrap(),
                "--channel",
                "outer",
                "--agent",
                "infra",
            ],
        )
        .status
        .success()
    );
    assert!(run(&home, &["channel", "start", "outer"]).status.success());

    assert!(
        run(
            &home,
            &["channel", "create", "inner", "--agent", "reviewer"]
        )
        .status
        .success()
    );
    assert!(
        run(
            &home,
            &[
                "bind",
                nested.to_str().unwrap(),
                "--channel",
                "inner",
                "--agent",
                "reviewer",
            ],
        )
        .status
        .success()
    );

    let context = run_in(&home, &nested, &["agent", "context", "--json"]);
    assert!(!context.status.success());
    assert_eq!(
        envelope(&context)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    let context = run_in(&home, &first, &["agent", "context", "--json"]);
    assert!(context.status.success());
    assert_eq!(
        envelope(&context)["context"]["channel"].as_str(),
        Some("outer")
    );

    assert!(run(&home, &["channel", "start", "inner"]).status.success());
    let context = run_in(&home, &nested, &["agent", "context", "--json"]);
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
    let context = run_in(&home, &nested, &["agent", "context", "--json"]);
    assert!(!context.status.success());
    assert_eq!(
        envelope(&context)["error"]["code"].as_str(),
        Some("channel_stopped")
    );
    let context = run_in(&home, &first, &["agent", "context", "--json"]);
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

#[test]
fn rejects_ties_at_the_deepest_root() {
    let home = home();
    let (base, first, _) = git_worktrees();
    let mut child = start(&home);
    wait_ready(&home);

    assert!(
        run(&home, &["channel", "create", "one", "--agent", "alpha"])
            .status
            .success()
    );
    assert!(
        run(
            &home,
            &[
                "bind",
                first.to_str().unwrap(),
                "--channel",
                "one",
                "--agent",
                "alpha",
            ],
        )
        .status
        .success()
    );
    assert!(run(&home, &["channel", "start", "one"]).status.success());

    assert!(
        run(&home, &["channel", "create", "two", "--agent", "beta"])
            .status
            .success()
    );
    assert!(
        run(
            &home,
            &[
                "bind",
                first.to_str().unwrap(),
                "--channel",
                "two",
                "--agent",
                "beta",
            ],
        )
        .status
        .success()
    );
    assert!(run(&home, &["channel", "start", "two"]).status.success());

    let context = run_in(&home, &first, &["agent", "context", "--json"]);
    assert!(!context.status.success());
    assert_eq!(context.status.code(), Some(3));
    assert_eq!(
        envelope(&context)["error"]["code"].as_str(),
        Some("ambiguous_binding")
    );

    let service_stop = run(&home, &["service", "stop"]);
    assert!(service_stop.status.success());
    wait_exit(&mut child);
    cleanup(&home);
    let _ = fs::remove_dir_all(base);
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
    assert!(
        run(
            &home,
            &[
                "bind",
                first.to_str().unwrap(),
                "--channel",
                "cleanroom",
                "--agent",
                "infra",
            ],
        )
        .status
        .success()
    );
    assert!(
        run(
            &home,
            &[
                "bind",
                second.to_str().unwrap(),
                "--channel",
                "cleanroom",
                "--agent",
                "owner",
            ],
        )
        .status
        .success()
    );
    assert!(
        run(
            &home,
            &[
                "bind",
                observer.to_str().unwrap(),
                "--channel",
                "cleanroom",
                "--agent",
                "observer",
            ],
        )
        .status
        .success()
    );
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
    assert!(
        run(
            &home,
            &[
                "bind",
                third.to_str().unwrap(),
                "--channel",
                "payroll",
                "--agent",
                "clerk",
            ],
        )
        .status
        .success()
    );

    let send = |cwd: &Path, payload: &Value| {
        run_stdin(
            &home,
            cwd,
            &["agent", "send", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    };
    let reply = |cwd: &Path, payload: &Value| {
        run_stdin(
            &home,
            cwd,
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
    assert!(send(&first, &question).status.success());
    child.kill().expect("kill the service after losing stdout");
    wait_exit(&mut child);

    let mut child = start(&home);
    wait_ready(&home);

    let output = run_in(
        &home,
        &first,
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

    let output = run_in(&home, &second, &["agent", "inbox", "--json"]);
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

    let output = run_in(&home, &third, &["agent", "inbox", "--json"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    let output = run_in(&home, &first, &["agent", "inbox", "--json"]);
    assert!(output.status.success());
    assert_eq!(envelope(&output)["data"]["count"].as_u64(), Some(0));

    let output = run_in(&home, &second, &["agent", "thread", &thread_id, "--json"]);
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["count"].as_u64(), Some(1));
    assert_eq!(value["data"]["messages"][0]["parent_id"].as_str(), None);

    let output = run_in(&home, &observer, &["agent", "thread", &thread_id, "--json"]);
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
    let output = reply(&second, &answer);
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

    let output = run_in(&home, &first, &["agent", "thread", &thread_id, "--json"]);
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

    let output = run_in(
        &home,
        &first,
        &["agent", "receipt", &operation_id, "--json"],
    );
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["state"].as_str(), Some("accepted"));
    assert_eq!(
        value["data"]["message_id"].as_str(),
        Some(message_id.as_str())
    );

    let output = run_in(
        &home,
        &second,
        &["agent", "receipt", &operation_id, "--json"],
    );
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unknown_receipt")
    );

    let output = send(&first, &question);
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
    let output = send(&first, &changed);
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(2));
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
    let output = send(&first, &override_field);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_payload")
    );

    let wrong_kind = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "answer",
        "body": "hello",
    });
    let output = send(&first, &wrong_kind);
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
    let output = send(&first, &unknown_recipient);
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
    let output = reply(&second, &invalid_parent);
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
    let output = send(&third, &stopped_send);
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );
    let output = run_in(&home, &third, &["agent", "inbox", "--json"]);
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    assert!(
        run(&home, &["channel", "stop", "cleanroom"])
            .status
            .success()
    );
    let output = send(&first, &question);
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("channel_stopped")
    );
    let output = run_in(&home, &second, &["agent", "thread", &thread_id, "--json"]);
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

    let output = run_in(
        &home,
        &first,
        &["agent", "receipt", &operation_id, "--json"],
    );
    assert!(output.status.success());
    assert_eq!(
        envelope(&output)["data"]["message_id"].as_str(),
        Some(message_id.as_str())
    );

    let output = run_in(&home, &first, &["agent", "thread", &thread_id, "--json"]);
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["count"].as_u64(), Some(2));
    assert_eq!(
        value["data"]["thread_id"].as_str(),
        Some(thread_id.as_str())
    );

    let output = send(&first, &question);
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
    assert!(
        run(
            &home,
            &[
                "bind",
                first.to_str().unwrap(),
                "--channel",
                "cleanroom",
                "--agent",
                "infra",
            ],
        )
        .status
        .success()
    );
    assert!(
        run(
            &home,
            &[
                "bind",
                second.to_str().unwrap(),
                "--channel",
                "cleanroom",
                "--agent",
                "owner",
            ],
        )
        .status
        .success()
    );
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
    let output = run_stdin(
        &home,
        &first,
        &["agent", "send", "--stdin", "--json"],
        payload.to_string().as_bytes(),
    );
    assert!(output.status.success());
    let value = envelope(&output);
    let thread_id = value["data"]["thread_id"].as_str().unwrap().to_owned();

    let output = run_in(&home, &first, &["agent", "thread", &thread_id, "--json"]);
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
    let home =
        std::env::temp_dir().join(format!("pq-{}-café-日本-{}", std::process::id(), &id[..8]));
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
    let home = std::env::temp_dir().join(format!("pq-long-{}-{}", &id[..8], long));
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
