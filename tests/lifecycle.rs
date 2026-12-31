#![cfg(unix)]

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn base() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    scratch::dir(format!("pq-life-{}-{}", std::process::id(), &id[..8]))
}

fn home(base: &Path) -> PathBuf {
    base.join("state")
}

fn config(base: &Path) -> PathBuf {
    base.join("config")
}

fn command_at(base: &Path, state: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command
        .args(args)
        .env("HOME", base)
        .env("POSTQUAY_HOME", state)
        .env("XDG_CONFIG_HOME", config(base));
    command
}

fn command(base: &Path, args: &[&str]) -> Command {
    command_at(base, &home(base), args)
}

fn run(base: &Path, args: &[&str]) -> Output {
    command(base, args).output().expect("run postquay")
}

fn run_at(base: &Path, state: &Path, args: &[&str]) -> Output {
    command_at(base, state, args)
        .output()
        .expect("run postquay")
}

fn run_in(base: &Path, cwd: &Path, args: &[&str]) -> Output {
    command(base, args)
        .current_dir(cwd)
        .output()
        .expect("run postquay")
}

fn run_stdin(base: &Path, cwd: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = command(base, args)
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

fn bind(base: &Path, path: &Path, channel: &str, agent: &str) -> String {
    let output = run(
        base,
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

fn session_run_in(base: &Path, cwd: &Path, binding: &str, args: &[&str]) -> Output {
    run_in(base, cwd, &session_args(binding, args))
}

fn session_run_stdin(
    base: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    run_stdin(base, cwd, &session_args(binding, args), input)
}

fn send(base: &Path, cwd: &Path, binding: &str, body: &str) -> Output {
    let payload = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "question",
        "subject": "Synthetic question",
        "body": body,
        "requires_response": true,
    });
    session_run_stdin(
        base,
        cwd,
        binding,
        &["agent", "send", "--stdin", "--json"],
        payload.to_string().as_bytes(),
    )
}

fn inbox_count(base: &Path, cwd: &Path, binding: &str) -> u64 {
    let output = session_run_in(base, cwd, binding, &["agent", "inbox", "--json"]);
    assert!(
        output.status.success(),
        "inbox failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    envelope(&output)["data"]["count"].as_u64().unwrap()
}

#[cfg(target_os = "linux")]
fn verify_unit(base: &Path, unit_path: &Path) {
    let output = Command::new("systemd-analyze")
        .args(["--user", "verify"])
        .arg(unit_path)
        .env("XDG_CONFIG_HOME", config(base))
        .env("HOME", base)
        .output();
    match output {
        Ok(output) => assert!(
            output.status.success(),
            "systemd-analyze failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("run systemd-analyze: {error}"),
    }
}

#[cfg(target_os = "linux")]
fn unit_environment(unit: &str, name: &str) -> String {
    let prefix = format!("Environment=\"{name}=");
    let start = unit.find(&prefix).expect("environment assignment") + prefix.len();
    let rest = &unit[start..];
    let end = rest.find('"').expect("environment terminator");
    rest[..end].replace("%%", "%")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

struct Guard {
    child: Child,
}

impl Guard {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl std::ops::Deref for Guard {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl std::ops::DerefMut for Guard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

fn start_at(base: &Path, state: &Path, args: &[&str]) -> Guard {
    Guard::new(
        command_at(base, state, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service"),
    )
}

fn start(base: &Path, args: &[&str]) -> Guard {
    start_at(base, &home(base), args)
}

fn wait_ready_at(base: &Path, state: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run_at(base, state, &["service", "status"]);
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

fn wait_ready(base: &Path) {
    wait_ready_at(base, &home(base));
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

struct Base {
    path: PathBuf,
}

impl Base {
    fn new() -> Self {
        let path = base();
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self { path }
    }
}

impl std::ops::Deref for Base {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn private_base() -> Base {
    Base::new()
}

fn cleanup(base: &Path) {
    let _ = fs::remove_dir_all(base);
}

#[test]
fn state_reports_and_persists_pause_offline() {
    let base = private_base();

    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["ok"].as_bool(), Some(true));
    assert_eq!(value["data"]["state"].as_str(), Some("stopped"));
    assert_eq!(value["data"]["paused"].as_bool(), Some(false));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(false));
    assert_eq!(value["data"]["installed_at_login"].as_bool(), Some(false));

    let value = envelope(&run(&base, &["service", "pause"]));
    assert_eq!(value["data"]["state"].as_str(), Some("stopped"));
    assert_eq!(value["data"]["paused"].as_bool(), Some(true));

    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["paused"].as_bool(), Some(true));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(false));

    let value = envelope(&run(&base, &["service", "resume"]));
    assert_eq!(value["data"]["paused"].as_bool(), Some(false));

    cleanup(&base);
}

#[test]
fn start_clears_manual_stop_and_preserves_pause_and_stopped_channels() {
    let base = private_base();
    let workspace = base.join("workspace");
    fs::create_dir(&workspace).unwrap();

    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    assert!(
        run(
            &base,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let binding = bind(&base, &workspace, "cleanroom", "infra");
    assert!(
        run(&base, &["channel", "start", "cleanroom"])
            .status
            .success()
    );
    assert!(
        run(&base, &["channel", "stop", "cleanroom", "--local"])
            .status
            .success()
    );

    let value = envelope(&run(&base, &["service", "pause"]));
    assert_eq!(value["data"]["state"].as_str(), Some("running"));
    assert_eq!(value["data"]["paused"].as_bool(), Some(true));

    let value = envelope(&run(&base, &["service", "stop"]));
    assert_eq!(value["data"]["state"].as_str(), Some("stopped"));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));
    wait_exit(&mut child);

    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["state"].as_str(), Some("stopped"));
    assert_eq!(value["data"]["paused"].as_bool(), Some(true));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));

    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["state"].as_str(), Some("running"));
    assert_eq!(value["data"]["paused"].as_bool(), Some(true));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(false));

    let context = session_run_in(&base, &workspace, &binding, &["agent", "context", "--json"]);
    assert!(!context.status.success());
    assert_eq!(
        envelope(&context)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    let value = envelope(&run(&base, &["service", "resume"]));
    assert_eq!(value["data"]["paused"].as_bool(), Some(false));
    let context = session_run_in(&base, &workspace, &binding, &["agent", "context", "--json"]);
    assert!(!context.status.success());
    assert_eq!(
        envelope(&context)["error"]["code"].as_str(),
        Some("channel_stopped")
    );

    assert!(
        run(&base, &["channel", "start", "cleanroom"])
            .status
            .success()
    );
    let context = session_run_in(&base, &workspace, &binding, &["agent", "context", "--json"]);
    assert!(context.status.success());
    assert_eq!(
        envelope(&context)["context"]["desired"].as_str(),
        Some("running")
    );

    assert!(run(&base, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&base);
}

#[test]
fn pause_blocks_sends_until_resume_across_restart() {
    let base = private_base();
    let infra = base.join("infra");
    let owner = base.join("owner");
    fs::create_dir(&infra).unwrap();
    fs::create_dir(&owner).unwrap();

    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    assert!(
        run(
            &base,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let infra_binding = bind(&base, &infra, "cleanroom", "infra");
    let owner_binding = bind(&base, &owner, "cleanroom", "owner");
    assert!(
        run(&base, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    let first = send(&base, &infra, &infra_binding, "first");
    assert!(first.status.success());
    let first_value = envelope(&first);
    let first_operation = first_value["data"]["operation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(inbox_count(&base, &owner, &owner_binding), 1);

    let value = envelope(&run(&base, &["service", "pause"]));
    assert_eq!(value["data"]["paused"].as_bool(), Some(true));
    assert!(
        session_run_in(
            &base,
            &infra,
            &infra_binding,
            &["agent", "context", "--json"]
        )
        .status
        .success()
    );

    let blocked = send(&base, &infra, &infra_binding, "second");
    assert_eq!(blocked.status.code(), Some(4));
    assert_eq!(
        envelope(&blocked)["error"]["code"].as_str(),
        Some("service_paused")
    );
    assert_eq!(
        envelope(&blocked)["error"]["retryable"].as_bool(),
        Some(true)
    );
    assert_eq!(inbox_count(&base, &owner, &owner_binding), 1);
    assert!(
        session_run_in(
            &base,
            &infra,
            &infra_binding,
            &["agent", "receipt", &first_operation, "--json"]
        )
        .status
        .success()
    );

    assert!(run(&base, &["service", "stop"]).status.success());
    wait_exit(&mut child);

    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["paused"].as_bool(), Some(true));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(false));

    let blocked = send(&base, &infra, &infra_binding, "second");
    assert_eq!(blocked.status.code(), Some(4));
    assert_eq!(
        envelope(&blocked)["error"]["code"].as_str(),
        Some("service_paused")
    );
    assert_eq!(inbox_count(&base, &owner, &owner_binding), 1);
    assert!(
        session_run_in(
            &base,
            &infra,
            &infra_binding,
            &["agent", "receipt", &first_operation, "--json"]
        )
        .status
        .success()
    );

    let value = envelope(&run(&base, &["service", "resume"]));
    assert_eq!(value["data"]["paused"].as_bool(), Some(false));
    assert!(
        send(&base, &infra, &infra_binding, "second")
            .status
            .success()
    );
    assert_eq!(inbox_count(&base, &owner, &owner_binding), 2);

    assert!(run(&base, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&base);
}

#[test]
fn pause_blocks_replies_and_keeps_existing_receipts() {
    let base = private_base();
    let infra = base.join("infra");
    let owner = base.join("owner");
    fs::create_dir(&infra).unwrap();
    fs::create_dir(&owner).unwrap();

    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    assert!(
        run(
            &base,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let infra_binding = bind(&base, &infra, "cleanroom", "infra");
    let owner_binding = bind(&base, &owner, "cleanroom", "owner");
    assert!(
        run(&base, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    let first = send(&base, &infra, &infra_binding, "question");
    assert!(first.status.success());
    let first_value = envelope(&first);
    let message_id = first_value["data"]["message_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let thread_id = first_value["data"]["thread_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let operation_id = first_value["data"]["operation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(
        envelope(&run(&base, &["service", "pause"]))["data"]["paused"].as_bool(),
        Some(true)
    );

    let reply_payload = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": message_id,
        "kind": "answer",
        "body": "blocked",
        "requires_response": false,
    });
    let reply = session_run_stdin(
        &base,
        &owner,
        &owner_binding,
        &["agent", "reply", "--stdin", "--json"],
        reply_payload.to_string().as_bytes(),
    );
    assert_eq!(reply.status.code(), Some(4));
    assert_eq!(
        envelope(&reply)["error"]["code"].as_str(),
        Some("service_paused")
    );
    assert!(
        session_run_in(
            &base,
            &infra,
            &infra_binding,
            &["agent", "receipt", &operation_id, "--json"]
        )
        .status
        .success()
    );

    assert_eq!(
        envelope(&run(&base, &["service", "resume"]))["data"]["paused"].as_bool(),
        Some(false)
    );
    let reply = session_run_stdin(
        &base,
        &owner,
        &owner_binding,
        &["agent", "reply", "--stdin", "--json"],
        reply_payload.to_string().as_bytes(),
    );
    assert!(reply.status.success());
    let thread = session_run_in(
        &base,
        &infra,
        &infra_binding,
        &["agent", "thread", &thread_id, "--json"],
    );
    assert!(thread.status.success());
    assert_eq!(envelope(&thread)["data"]["count"].as_u64(), Some(2));

    assert!(run(&base, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&base);
}

#[test]
fn failed_explicit_start_keeps_manual_stop() {
    let base = private_base();

    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    assert!(run(&base, &["service", "stop"]).status.success());
    wait_exit(&mut child);

    let journal = home(&base).join("journal.sqlite");
    fs::remove_file(&journal).unwrap();
    let target = base.join("target");
    fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, &journal).unwrap();

    let output = run(&base, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_state_directory")
    );
    assert_eq!(fs::read(&target).unwrap(), b"keep");

    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));

    cleanup(&base);
}

#[cfg(target_os = "linux")]
#[test]
fn login_skips_after_manual_stop_and_explicit_start_clears_it() {
    let base = private_base();
    let config = config(&base);

    let value = envelope(&run(&base, &["service", "install-at-login"]));
    assert_eq!(value["ok"].as_bool(), Some(true));
    assert_eq!(value["data"]["installed_at_login"].as_bool(), Some(true));
    assert_eq!(value["data"]["changed"].as_bool(), Some(true));
    let unit_path = PathBuf::from(value["data"]["unit_path"].as_str().unwrap());
    let wants_path = PathBuf::from(value["data"]["wants_path"].as_str().unwrap());
    assert!(unit_path.starts_with(&config));
    assert!(wants_path.starts_with(&config));
    let unit = fs::read_to_string(&unit_path).unwrap();
    assert!(unit.starts_with("# Managed by Postquay"));
    assert!(unit.contains("ExecStart="));
    assert!(unit.contains(" service run\n"));
    assert!(unit.contains("Environment=\"POSTQUAY_HOME="));
    assert!(unit.contains(home(&base).to_str().unwrap()));
    assert_eq!(fs::read_link(&wants_path).unwrap(), unit_path);
    verify_unit(&base, &unit_path);

    let value = envelope(&run(&base, &["service", "install-at-login"]));
    assert_eq!(value["data"]["changed"].as_bool(), Some(false));

    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["installed_at_login"].as_bool(), Some(true));

    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    let value = envelope(&run(&base, &["service", "stop"]));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));
    wait_exit(&mut child);

    // Simulate login by running the installed ExecStart command.
    let login = command(&base, &["service", "run"])
        .output()
        .expect("run installed command");
    assert!(login.status.success());
    let value = envelope(&login);
    assert_eq!(value["data"]["state"].as_str(), Some("skipped"));
    assert_eq!(value["data"]["reason"].as_str(), Some("manual_stop"));

    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["state"].as_str(), Some("stopped"));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));

    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["state"].as_str(), Some("running"));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(false));

    assert!(run(&base, &["service", "stop"]).status.success());
    wait_exit(&mut child);

    let value = envelope(&run(&base, &["service", "uninstall-at-login"]));
    assert_eq!(value["ok"].as_bool(), Some(true));
    assert_eq!(value["data"]["installed_at_login"].as_bool(), Some(false));
    assert_eq!(value["data"]["changed"].as_bool(), Some(true));
    assert!(!unit_path.exists());
    assert!(!wants_path.exists());

    let value = envelope(&run(&base, &["service", "uninstall-at-login"]));
    assert_eq!(value["data"]["changed"].as_bool(), Some(false));

    cleanup(&base);
}

#[cfg(target_os = "linux")]
#[test]
fn login_uses_the_pinned_state_path_with_dollars_and_percent_signs() {
    let base = private_base();
    let state = base.join("state with space $dollar %percent");

    let mut child = start_at(&base, &state, &["service", "start"]);
    wait_ready_at(&base, &state);
    let value = envelope(&run_at(&base, &state, &["service", "stop"]));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));
    wait_exit(&mut child);

    let value = envelope(&run_at(&base, &state, &["service", "install-at-login"]));
    assert_eq!(value["ok"].as_bool(), Some(true));
    let unit_path = PathBuf::from(value["data"]["unit_path"].as_str().unwrap());
    let unit = fs::read_to_string(&unit_path).unwrap();
    assert!(unit.contains("Environment=\"POSTQUAY_HOME="));
    assert!(unit.contains("$dollar"));
    assert!(unit.contains("%%percent"));
    verify_unit(&base, &unit_path);

    let pinned = unit_environment(&unit, "POSTQUAY_HOME");
    assert_eq!(pinned, state.to_str().unwrap());

    // Apply the pinned unit environment as the login supervisor would.
    let mut child = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["service", "run"])
        .env("POSTQUAY_HOME", &pinned)
        .env("XDG_CONFIG_HOME", config(&base))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn login command");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("login command did not honour manual stop");
        }
        sleep(Duration::from_millis(25));
    }
    let output = child.wait_with_output().expect("wait for login command");
    assert!(output.status.success());
    let value = envelope(&output);
    assert_eq!(value["data"]["state"].as_str(), Some("skipped"));
    assert_eq!(value["data"]["reason"].as_str(), Some("manual_stop"));

    let value = envelope(&run_at(&base, &state, &["service", "state"]));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));

    assert!(
        run_at(&base, &state, &["service", "uninstall-at-login"])
            .status
            .success()
    );
    cleanup(&base);
}

#[cfg(target_os = "linux")]
#[test]
fn install_refuses_an_unrelated_unit_and_preserves_it() {
    let base = private_base();
    let unit_dir = config(&base).join("systemd/user");
    fs::create_dir_all(&unit_dir).unwrap();
    let unit = unit_dir.join("postquay.service");
    fs::write(&unit, "[Unit]\nDescription=Other\n").unwrap();

    let output = run(&base, &["service", "install-at-login"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unit_conflict")
    );
    assert_eq!(
        fs::read_to_string(&unit).unwrap(),
        "[Unit]\nDescription=Other\n"
    );

    let output = run(&base, &["service", "uninstall-at-login"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unit_conflict")
    );
    assert_eq!(
        fs::read_to_string(&unit).unwrap(),
        "[Unit]\nDescription=Other\n"
    );

    cleanup(&base);
}

#[cfg(target_os = "linux")]
#[test]
fn login_run_starts_when_not_manually_stopped() {
    let base = private_base();
    assert!(
        run(&base, &["service", "install-at-login"])
            .status
            .success()
    );

    let mut child = start(&base, &["service", "run"]);
    wait_ready(&base);
    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["state"].as_str(), Some("running"));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(false));

    assert!(run(&base, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    assert!(
        run(&base, &["service", "uninstall-at-login"])
            .status
            .success()
    );
    cleanup(&base);
}

#[test]
fn stop_is_idempotent_and_records_manual_stop_offline() {
    let base = private_base();

    let value = envelope(&run(&base, &["service", "stop"]));
    assert_eq!(value["data"]["state"].as_str(), Some("stopped"));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));

    let value = envelope(&run(&base, &["service", "stop"]));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));

    let value = envelope(&run(&base, &["service", "state"]));
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(true));

    cleanup(&base);
}

#[test]
fn lifecycle_admin_commands_refuse_a_local_channel() {
    let base = private_base();
    let mut child = start(&base, &["service", "start"]);
    wait_ready(&base);
    assert!(
        run(
            &base,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let ticket = Uuid::new_v4().to_string();
    for args in [
        &[
            "channel",
            "preview",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--action",
            "archive",
        ][..],
        &[
            "channel",
            "archive",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--ticket",
            &ticket,
            "--confirm",
            "ARCHIVE cleanroom 00000000",
        ][..],
        &[
            "channel",
            "restore",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--ticket",
            &ticket,
            "--confirm",
            "RESTORE cleanroom 00000000",
        ][..],
        &[
            "channel",
            "status",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
        ][..],
    ] {
        let output = run(&base, args);
        let value = envelope(&output);
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("unsupported"),
            "{args:?}: {value}"
        );
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }

    // Without the typed phrase, a non-terminal run is refused before the
    // daemon call; the phrase is never supplied automatically.
    let output = run(
        &base,
        &[
            "channel",
            "archive",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--ticket",
            &ticket,
        ],
    );
    let value = envelope(&output);
    assert_eq!(
        value["error"]["code"].as_str(),
        Some("confirmation_required")
    );
    assert_eq!(output.status.code(), Some(2));

    assert!(run(&base, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&base);
}

/// Ctrl-C belongs to the program that was launched, and a request to end reaches
/// it. The launcher stays until it is gone, because it closes the session.
#[cfg(unix)]
#[test]
fn a_launcher_outlives_its_program() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;

    /// Clean both process groups if an assertion fails during the launch.
    struct GroupGuard {
        child: Child,
        pgid: i32,
        agent_group: Option<i32>,
        reaped: bool,
    }

    impl GroupGuard {
        fn wait_and_clean(mut self) -> std::process::ExitStatus {
            // Wait without reaping so `pgid` cannot be recycled before any
            // stray descendant in the group is killed.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        self.pgid as libc::id_t,
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                    )
                };
                if rc == 0 && info.si_code != 0 {
                    break;
                }
                if rc == 0 {
                    assert!(Instant::now() < deadline, "launcher did not exit");
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let error = std::io::Error::last_os_error();
                assert_eq!(error.kind(), std::io::ErrorKind::Interrupted, "{error}");
            }
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
            let status = self.child.wait().expect("wait");
            self.reaped = true;
            status
        }
    }

    impl Drop for GroupGuard {
        fn drop(&mut self) {
            if !self.reaped {
                unsafe {
                    if let Some(agent_group) = self.agent_group {
                        libc::kill(-agent_group, libc::SIGKILL);
                    }
                    libc::kill(-self.pgid, libc::SIGKILL);
                }
                let _ = self.child.wait();
                self.reaped = true;
            }
        }
    }

    let base = private_base();
    let mut service = start(&base, &["service", "start"]);
    wait_ready(&base);
    let workspace = base.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let created = run(
        &base,
        &["channel", "create", "synthetic", "--agent", "infra"],
    );
    assert!(created.status.success(), "{created:?}");
    let binding = bind(&base, &workspace, "synthetic", "infra");
    let script = "trap 'echo caught' INT; trap 'exit 7' TERM; echo $$; \
                  while :; do sleep 0.05; done";
    let mut launcher = command(
        &base,
        &[
            "session",
            "launch",
            "--binding",
            &binding,
            "--",
            "sh",
            "-c",
            script,
        ],
    );
    launcher
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = launcher.spawn().expect("launch");
    let pgid = child.id() as i32;
    let mut launcher = GroupGuard {
        child,
        pgid,
        agent_group: None,
        reaped: false,
    };
    let stdout = launcher.child.stdout.take().expect("stdout");
    let (shown, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if shown.send(line).is_err() {
                break;
            }
        }
    });
    let receive = || {
        lines
            .recv_timeout(Duration::from_secs(10))
            .expect("agent output")
    };
    let agent: i32 = receive().parse().expect("agent PID");
    launcher.agent_group = Some(agent);
    assert_eq!(unsafe { libc::getpgid(agent) }, agent);
    let signal = |signal| unsafe { libc::kill(pgid, signal) };
    assert_eq!(signal(libc::SIGINT), 0);
    assert_eq!(receive(), "caught");
    assert!(launcher.child.try_wait().expect("launcher state").is_none());
    assert_eq!(signal(libc::SIGTERM), 0);
    let status = launcher.wait_and_clean();
    assert_eq!(status.code(), Some(7), "{status:?}");

    let mut master = -1;
    let mut slave = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let mut master = unsafe { fs::File::from_raw_fd(master) };
    let slave = unsafe { fs::File::from_raw_fd(slave) };
    let mut interactive = command(
        &base,
        &[
            "session",
            "launch",
            "--binding",
            &binding,
            "--",
            "sh",
            "-c",
            "count=0; trap 'count=$((count+1)); echo caught' INT; echo agent-pid:$$; \
         while [ \"$count\" -eq 0 ]; do sleep 0.05; done; sleep 0.2; exit \"$count\"",
        ],
    );
    interactive
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    unsafe {
        interactive.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = interactive.spawn().expect("interactive launch");
    let mut interactive = GroupGuard {
        pgid: child.id() as i32,
        child,
        agent_group: None,
        reaped: false,
    };
    let output = master.try_clone().expect("PTY output");
    let (shown, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if shown.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    let agent = loop {
        let line = lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| panic!("interactive agent did not start: {error}; {seen:?}"));
        if let Some(pid) = line.strip_prefix("agent-pid:") {
            break pid.parse().expect("interactive agent PID");
        }
        seen.push(line);
    };
    interactive.agent_group = Some(agent);
    master.write_all(b"\x03").expect("Ctrl+C");
    let status = interactive.wait_and_clean();
    assert_eq!(
        status.code(),
        Some(1),
        "Ctrl+C should run the trap once: {status:?}"
    );

    let _ = run(&base, &["service", "stop"]);
    wait_exit(&mut service.child);
    cleanup(&base);
}
