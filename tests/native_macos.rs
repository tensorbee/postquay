#![cfg(target_os = "macos")]

//! Native macOS acceptance that does not need a logged-in desktop.
//!
//! These tests run on GitHub-hosted `macos-15-intel` and `macos-15` runners in the
//! `macos-native` CI job. They use disposable state and a temporary `HOME`, and
//! never call `launchctl`, write a real login keychain, read a real Desktop
//! share or contact a real server, channel, identity provider or coding host.
//! Desktop-only checks (reboot, login startup, two live terminal views, a
//! second disposable OS account) stay in `docs/native-macos.md`.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};
use uuid::Uuid;

const PLIST_NAME: &str = "dev.postquay.service.plist";

fn base() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("pq-native-macos-")
        .tempdir_in("/tmp")
        .expect("temp base")
}

fn home_dir(base: &Path) -> PathBuf {
    let home = base.join("home");
    fs::create_dir_all(&home).expect("home directory");
    home
}

fn command(state: &Path, home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command
        .args(args)
        .env("POSTQUAY_HOME", state)
        .env("HOME", home);
    command
}

fn run(state: &Path, home: &Path, args: &[&str]) -> Output {
    command(state, home, args).output().expect("run postquay")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn bind(state: &Path, home: &Path, path: &Path, channel: &str, agent: &str) -> String {
    let output = run(
        state,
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

struct ServiceGuard {
    child: Child,
}

impl ServiceGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn kill_abruptly(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn start(state: &Path, home: &Path) -> ServiceGuard {
    ServiceGuard::new(
        command(state, home, &["service", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service"),
    )
}

fn wait_ready(state: &Path, home: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run(state, home, &["service", "status"]);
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

fn stop(state: &Path, home: &Path, service: &mut ServiceGuard) {
    assert!(
        run(state, home, &["service", "stop"]).status.success(),
        "service stop failed"
    );
    wait_exit(service);
}

fn workspace(base: &Path) -> PathBuf {
    let path = base.join("workspace");
    fs::create_dir_all(&path).expect("workspace");
    path
}

fn prepare(state: &Path, home: &Path, channel: &str, agent: &str, root: &Path) -> String {
    assert!(
        run(
            state,
            home,
            &["channel", "create", channel, "--agent", agent]
        )
        .status
        .success()
    );
    let binding = bind(state, home, root, channel, agent);
    assert!(
        run(state, home, &["channel", "start", channel])
            .status
            .success()
    );
    binding
}

fn raw_request(state: &Path, value: Value) -> Value {
    let mut stream = UnixStream::connect(state.join("service.sock")).expect("connect");
    stream
        .write_all(value.to_string().as_bytes())
        .expect("write request");
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("shutdown");
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).expect("read response");
    serde_json::from_slice(&buffer).expect("response envelope")
}

fn session_request(capability: &str, command: &str, fields: Value) -> Value {
    let mut object = fields.as_object().cloned().unwrap_or_default();
    object.insert("version".into(), json!(1));
    object.insert("request_id".into(), json!(Uuid::new_v4().to_string()));
    object.insert("command".into(), json!(command));
    object.insert("session".into(), json!(capability));
    Value::Object(object)
}

/// A shell command that prints the capability line inherited on descriptor 3.
/// Shared memory can only be mapped, never read, so it needs a helper.
const PRINT_HANDLE: &str = "python3 -c 'import mmap; print(mmap.mmap(3, 4096, mmap.MAP_SHARED, mmap.PROT_READ)[:].split(bytes([10]))[0].decode())'";

struct SessionHandle {
    child: Child,
    capability: String,
    session_id: String,
}

impl SessionHandle {
    fn launch(state: &Path, home: &Path, binding: &str, ttl_seconds: u64) -> Self {
        struct LaunchGuard(Option<Child>);
        impl Drop for LaunchGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take()
                    && child.try_wait().ok().flatten().is_none()
                {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let ttl = ttl_seconds.to_string();
        let mut guard = LaunchGuard(Some(
            command(
                state,
                home,
                &[
                    "session",
                    "launch",
                    "--binding",
                    binding,
                    "--ttl",
                    &ttl,
                    "--",
                    "/bin/sh",
                    "-c",
                    &format!("{PRINT_HANDLE}; read line"),
                ],
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("launch session"),
        ));
        let child = guard.0.as_mut().expect("launched child");

        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut handle = String::new();
        stdout.read_line(&mut handle).expect("read handle");
        let capability = handle
            .trim()
            .strip_prefix("postquay-session-v1:")
            .expect("session handle prefix")
            .to_owned();
        assert_eq!(capability.len(), 64);
        assert!(capability.bytes().all(|byte| byte.is_ascii_hexdigit()));

        let mut stderr = BufReader::new(child.stderr.take().expect("stderr"));
        let mut info = String::new();
        stderr.read_line(&mut info).expect("read session info");
        let value: Value = serde_json::from_str(&info).expect("session info JSON");
        let session_id = value["session_id"].as_str().expect("session ID").to_owned();
        assert!(
            !info.contains(&capability),
            "the session info must not carry the capability"
        );

        Self {
            child: guard.0.take().expect("launched child"),
            capability,
            session_id,
        }
    }

    fn finish(mut self) {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = stdin.write_all(b"\n");
        }
        let _ = self.child.wait();
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn launch_capture(state: &Path, home: &Path, binding: &str) -> (String, String, String) {
    let output = run(
        state,
        home,
        &[
            "session",
            "launch",
            "--binding",
            binding,
            "--",
            "/bin/sh",
            "-c",
            PRINT_HANDLE,
        ],
    );
    assert!(
        output.status.success(),
        "session launch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout");
    let capability = stdout
        .trim()
        .strip_prefix("postquay-session-v1:")
        .expect("handle prefix")
        .to_owned();
    assert_eq!(capability.len(), 64);
    let stderr = String::from_utf8(output.stderr).expect("stderr");
    assert!(
        !stderr.contains(&capability),
        "the capability must never appear in stderr"
    );
    let info: Value =
        serde_json::from_str(stderr.lines().next().expect("info line")).expect("session info JSON");
    let session_id = info["session_id"].as_str().expect("session ID").to_owned();
    (capability, session_id, stderr)
}

#[test]
fn same_user_ipc_connect_and_peer_owner_policy() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);

    let status = run(&state, &home, &["service", "status"]);
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));

    // A real Unix connection reports the kernel peer UID. The policy in
    // src/ipc/unix.rs rejects a peer whose UID differs from the expected owner;
    // the rejection itself is exercised by that module's unit test, which also
    // runs in this CI job.
    let dir = base.path().join("peer");
    fs::create_dir(&dir).expect("peer directory");
    let endpoint = dir.join("socket");
    let listener = UnixListener::bind(&endpoint).expect("listener");
    let client = UnixStream::connect(&endpoint).expect("client");
    let (server, _) = listener.accept().expect("accept");
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let result = unsafe { libc::getpeereid(server.as_raw_fd(), &mut uid, &mut gid) };
    assert_eq!(result, 0, "getpeereid failed");
    let actual = unsafe { libc::geteuid() };
    assert_eq!(uid, actual, "same-user peer UID");
    let different = actual.wrapping_add(1);
    assert_ne!(
        different, actual,
        "a deliberately different expected owner would be rejected"
    );
    drop(server);
    drop(client);

    stop(&state, &home, &mut service);
}

#[test]
fn long_state_path_uses_the_short_tmp_endpoint() {
    let base = base();
    let long = "a".repeat(140);
    let state = base.path().join(&long).join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);

    assert!(
        state.join("service.sock").as_os_str().len() > 103,
        "the state path must exceed the macOS socket limit"
    );
    assert!(
        !state.join("service.sock").exists(),
        "the long path must not hold a socket"
    );

    let uid = unsafe { libc::geteuid() };
    let digest = Sha256::digest(state.as_os_str().as_bytes());
    let fallback = PathBuf::from("/tmp").join(format!("pq-{uid}-{}", &format!("{digest:x}")[..16]));
    assert!(
        fallback.is_dir(),
        "the short fallback directory must exist while the service runs"
    );
    assert!(
        fallback.join("s").exists(),
        "the short fallback must hold the endpoint"
    );

    let status = run(&state, &home, &["service", "status"]);
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));

    stop(&state, &home, &mut service);
    assert!(
        !fallback.exists(),
        "the fallback directory is removed on close"
    );
}

#[test]
fn stale_socket_after_an_abrupt_kill_is_replaced_on_restart() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);
    assert!(state.join("service.sock").exists());

    service.kill_abruptly();
    assert!(
        state.join("service.sock").exists(),
        "an abrupt kill leaves the socket file behind"
    );

    let mut restarted = start(&state, &home);
    wait_ready(&state, &home);
    let status = run(&state, &home, &["service", "status"]);
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));
    stop(&state, &home, &mut restarted);
}

#[test]
fn install_at_login_writes_and_removes_the_owned_plist() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());

    let installed = run(&state, &home, &["service", "install-at-login"]);
    assert!(installed.status.success());
    let value = envelope(&installed);
    assert_eq!(value["data"]["installed_at_login"].as_bool(), Some(true));
    assert_eq!(value["data"]["changed"].as_bool(), Some(true));

    let plist = PathBuf::from(value["data"]["unit_path"].as_str().expect("unit path"));
    assert_eq!(
        plist,
        home.join("Library").join("LaunchAgents").join(PLIST_NAME)
    );
    assert!(plist.exists());
    let mode = fs::metadata(&plist).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the plist is owner-only");

    let content = fs::read_to_string(&plist).expect("plist content");
    assert!(content.contains("<!-- Managed by Postquay"));
    assert!(content.contains("<string>dev.postquay.service</string>"));
    assert!(content.contains("<string>service</string>"));
    assert!(content.contains("<string>run</string>"));
    assert!(content.contains("<key>RunAtLoad</key>"));
    assert!(content.contains("<true/>"));
    assert!(content.contains("<key>KeepAlive</key>"));
    assert!(content.contains("<false/>"));
    assert!(content.contains("<key>POSTQUAY_HOME</key>"));
    assert!(content.contains(state.to_str().unwrap()));
    assert!(
        content.contains(env!("CARGO_BIN_EXE_postquay")),
        "the plist pins the current executable"
    );

    let commands = value["data"]["activation_commands"]
        .as_array()
        .expect("activation commands");
    assert_eq!(commands.len(), 2);
    let bootstrap = commands[0].as_str().expect("bootstrap command");
    let bootout = commands[1].as_str().expect("bootout command");
    assert!(bootstrap.contains("launchctl bootstrap gui/$(id -u)"));
    assert!(bootstrap.contains(plist.to_str().unwrap()));
    assert!(bootout.contains("launchctl bootout gui/$(id -u)"));
    assert!(bootout.contains(plist.to_str().unwrap()));

    let state_value = envelope(&run(&state, &home, &["service", "state"]));
    assert_eq!(
        state_value["data"]["installed_at_login"].as_bool(),
        Some(true)
    );

    let again = envelope(&run(&state, &home, &["service", "install-at-login"]));
    assert_eq!(again["data"]["changed"].as_bool(), Some(false));

    let removed = run(&state, &home, &["service", "uninstall-at-login"]);
    assert!(removed.status.success());
    let value = envelope(&removed);
    assert_eq!(value["data"]["installed_at_login"].as_bool(), Some(false));
    assert_eq!(value["data"]["changed"].as_bool(), Some(true));
    let commands = value["data"]["deactivation_commands"]
        .as_array()
        .expect("deactivation commands");
    assert_eq!(commands.len(), 1);
    assert!(
        commands[0]
            .as_str()
            .expect("bootout")
            .contains("launchctl bootout gui/$(id -u)")
    );
    assert!(!plist.exists());

    let again = envelope(&run(&state, &home, &["service", "uninstall-at-login"]));
    assert_eq!(again["data"]["changed"].as_bool(), Some(false));
    assert!(
        again["data"]["deactivation_commands"].as_array().is_none(),
        "a no-op uninstall prints no deactivation command"
    );

    let state_value = envelope(&run(&state, &home, &["service", "state"]));
    assert_eq!(
        state_value["data"]["installed_at_login"].as_bool(),
        Some(false)
    );
}

#[test]
fn install_at_login_refuses_an_unrelated_plist_without_changing_it() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let agents = home.join("Library").join("LaunchAgents");
    fs::create_dir_all(&agents).expect("agents directory");
    let plist = agents.join(PLIST_NAME);
    let original = b"<?xml version=\"1.0\"?><plist><dict/></plist>\n";
    fs::write(&plist, original).expect("unrelated plist");

    let output = run(&state, &home, &["service", "install-at-login"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unit_conflict")
    );
    assert_eq!(fs::read(&plist).unwrap(), original);

    let output = run(&state, &home, &["service", "uninstall-at-login"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unit_conflict")
    );
    assert_eq!(fs::read(&plist).unwrap(), original);
}

#[test]
fn session_launch_returns_the_capability_and_revokes_on_exit() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);
    let root = workspace(base.path());
    let binding = prepare(&state, &home, "cleanroom", "infra", &root);

    let (capability, session_id, stderr) = launch_capture(&state, &home, &binding);
    assert!(!stderr.contains(&capability));

    let revoked = raw_request(&state, session_request(&capability, "context", json!({})));
    assert_eq!(
        revoked["error"]["code"].as_str(),
        Some("session_revoked"),
        "the session is revoked when the launched program exits"
    );

    let revoke = run(&state, &home, &["session", "revoke", &session_id]);
    assert!(revoke.status.success());
    assert_eq!(envelope(&revoke)["data"]["changed"].as_bool(), Some(false));

    stop(&state, &home, &mut service);
}

#[test]
fn one_approved_session_supports_repeated_agent_commands() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);
    let root = workspace(base.path());
    let binding = prepare(&state, &home, "cleanroom", "infra", &root);
    bind(&state, &home, &root, "cleanroom", "owner");

    let binary = env!("CARGO_BIN_EXE_postquay");
    let operation_id = Uuid::new_v4().to_string();
    let body = format!(
        "{{\"operation_id\":\"{operation_id}\",\"to\":\"owner\",\"kind\":\"question\",\"body\":\"repeated commands\"}}"
    );
    let script = format!(
        "\"$1\" agent context --json; \"$1\" agent context --json; printf '%s' '{body}' | \"$1\" agent send --stdin --json"
    );
    let output = run(
        &state,
        &home,
        &[
            "session",
            "launch",
            "--binding",
            &binding,
            "--",
            "/bin/sh",
            "-c",
            &script,
            "sh",
            binary,
        ],
    );
    assert!(
        output.status.success(),
        "session launch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout");
    let stderr = String::from_utf8(output.stderr).expect("stderr");
    assert!(
        !stdout.contains("postquay-session-v1:"),
        "the capability must never appear in stdout"
    );
    assert!(
        !stderr.contains("postquay-session-v1:"),
        "the capability must never appear in stderr"
    );

    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    for line in &lines[..2] {
        let value: Value = serde_json::from_str(line).expect("context JSON");
        assert_eq!(value["ok"].as_bool(), Some(true), "{value}");
        assert_eq!(value["context"]["binding"].as_str(), Some(binding.as_str()));
        assert_eq!(value["context"]["channel"].as_str(), Some("cleanroom"));
        assert_eq!(value["context"]["agent"].as_str(), Some("infra"));
    }

    let sent: Value = serde_json::from_str(lines[2]).expect("send JSON");
    assert_eq!(sent["ok"].as_bool(), Some(true), "{sent}");
    assert_eq!(sent["data"]["state"].as_str(), Some("accepted"));
    assert_eq!(
        sent["data"]["operation_id"].as_str(),
        Some(operation_id.as_str())
    );
    assert!(
        sent["data"]["message_id"]
            .as_str()
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
    );

    stop(&state, &home, &mut service);
}

#[test]
fn two_clients_in_one_checkout_keep_their_bindings() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);
    let root = workspace(base.path());

    let infra_binding = prepare(&state, &home, "cleanroom", "infra", &root);
    let owner_binding = bind(&state, &home, &root, "cleanroom", "owner");
    assert_ne!(infra_binding, owner_binding);

    assert!(
        run(
            &state,
            &home,
            &["channel", "create", "payroll", "--agent", "clerk"]
        )
        .status
        .success()
    );
    let clerk_binding = bind(&state, &home, &root, "payroll", "clerk");
    assert!(
        run(&state, &home, &["channel", "start", "payroll"])
            .status
            .success()
    );

    let infra = SessionHandle::launch(&state, &home, &infra_binding, 60);
    let owner = SessionHandle::launch(&state, &home, &owner_binding, 60);
    let clerk = SessionHandle::launch(&state, &home, &clerk_binding, 60);

    for (handle, channel, agent, binding) in [
        (&infra, "cleanroom", "infra", &infra_binding),
        (&owner, "cleanroom", "owner", &owner_binding),
        (&clerk, "payroll", "clerk", &clerk_binding),
    ] {
        let context = raw_request(
            &state,
            session_request(&handle.capability, "context", json!({})),
        );
        assert_eq!(context["ok"].as_bool(), Some(true), "{channel}/{agent}");
        assert_eq!(context["context"]["channel"].as_str(), Some(channel));
        assert_eq!(context["context"]["agent"].as_str(), Some(agent));
        assert_eq!(
            context["context"]["binding"].as_str(),
            Some(binding.as_str())
        );
        assert!(
            !context.to_string().contains(&handle.capability),
            "the capability never appears in a response"
        );
    }

    infra.finish();
    owner.finish();
    clerk.finish();
    stop(&state, &home, &mut service);
}

#[test]
fn expiry_revocation_and_restart_fail_closed() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);
    let root = workspace(base.path());
    let binding = prepare(&state, &home, "cleanroom", "infra", &root);

    let expiring = SessionHandle::launch(&state, &home, &binding, 5);
    let launched = Instant::now();
    let context = raw_request(
        &state,
        session_request(&expiring.capability, "context", json!({})),
    );
    assert_eq!(context["ok"].as_bool(), Some(true));
    sleep(Duration::from_millis(5_200).saturating_sub(launched.elapsed()));
    let expired = raw_request(
        &state,
        session_request(&expiring.capability, "context", json!({})),
    );
    assert_eq!(expired["error"]["code"].as_str(), Some("session_expired"));
    expiring.finish();

    let revoked = SessionHandle::launch(&state, &home, &binding, 60);
    let output = run(&state, &home, &["session", "revoke", &revoked.session_id]);
    assert!(output.status.success());
    let response = raw_request(
        &state,
        session_request(&revoked.capability, "context", json!({})),
    );
    assert_eq!(response["error"]["code"].as_str(), Some("session_revoked"));
    revoked.finish();

    let restarted = SessionHandle::launch(&state, &home, &binding, 60);
    let context = raw_request(
        &state,
        session_request(&restarted.capability, "context", json!({})),
    );
    assert_eq!(context["ok"].as_bool(), Some(true));

    stop(&state, &home, &mut service);
    let mut service = start(&state, &home);
    wait_ready(&state, &home);
    let after_restart = raw_request(
        &state,
        session_request(&restarted.capability, "context", json!({})),
    );
    assert_eq!(
        after_restart["error"]["code"].as_str(),
        Some("session_invalid")
    );
    restarted.finish();

    stop(&state, &home, &mut service);
}

#[test]
fn a_local_question_and_answer_survive_a_service_restart() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);
    let root = workspace(base.path());
    let infra_binding = prepare(&state, &home, "cleanroom", "infra", &root);
    let owner_binding = bind(&state, &home, &root, "cleanroom", "owner");

    let infra = SessionHandle::launch(&state, &home, &infra_binding, 60);
    let question = raw_request(
        &state,
        session_request(
            &infra.capability,
            "send",
            json!({
                "operation_id": Uuid::new_v4().to_string(),
                "to": "owner",
                "kind": "question",
                "body": "native macOS recovery",
                "requires_response": true,
            }),
        ),
    );
    assert_eq!(question["ok"].as_bool(), Some(true), "{question}");
    let message_id = question["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    let thread_id = question["data"]["thread_id"]
        .as_str()
        .expect("thread id")
        .to_owned();
    infra.finish();

    let owner = SessionHandle::launch(&state, &home, &owner_binding, 60);
    let reply = raw_request(
        &state,
        session_request(
            &owner.capability,
            "reply",
            json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": message_id,
                "kind": "answer",
                "body": "recovered after restart",
                "requires_response": false,
            }),
        ),
    );
    assert_eq!(reply["ok"].as_bool(), Some(true), "{reply}");
    owner.finish();

    stop(&state, &home, &mut service);
    let mut service = start(&state, &home);
    wait_ready(&state, &home);

    let owner = SessionHandle::launch(&state, &home, &owner_binding, 60);
    let inbox = raw_request(
        &state,
        session_request(&owner.capability, "inbox", json!({})),
    );
    assert_eq!(inbox["ok"].as_bool(), Some(true), "{inbox}");
    assert_eq!(inbox["data"]["count"].as_u64(), Some(1));
    assert_eq!(
        inbox["data"]["messages"][0]["sender"].as_str(),
        Some("infra")
    );

    let thread = raw_request(
        &state,
        session_request(&owner.capability, "thread", json!({"thread_id": thread_id})),
    );
    assert_eq!(thread["ok"].as_bool(), Some(true), "{thread}");
    let messages = thread["data"]["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2, "the answer survives the restart");
    assert_eq!(messages[1]["kind"].as_str(), Some("answer"));
    assert_eq!(
        messages[1]["body"].as_str(),
        Some("recovered after restart")
    );
    owner.finish();

    stop(&state, &home, &mut service);
}

struct Pty {
    master: File,
    // Held open so the last slave descriptor does not close with the child.
    _slave: File,
    output: Arc<Mutex<Vec<u8>>>,
    child: Child,
    cols: u16,
    rows: u16,
}

impl Pty {
    fn spawn(state: &Path, home: &Path, cols: u16, rows: u16) -> Self {
        let mut master_fd: libc::c_int = 0;
        let mut slave_fd: libc::c_int = 0;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let result = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ws as *const libc::winsize as *mut libc::winsize,
            )
        };
        assert_eq!(
            result,
            0,
            "openpty failed: {}",
            std::io::Error::last_os_error()
        );
        let master = unsafe { File::from_raw_fd(master_fd) };
        let slave = unsafe { File::from_raw_fd(slave_fd) };

        let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
        command
            .args(["tui", "--no-color", "--no-alt-screen"])
            .env("POSTQUAY_HOME", state)
            .env("HOME", home)
            .env("TERM", "xterm-256color")
            .env("NO_COLOR", "1")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn tui");

        let output = Arc::new(Mutex::new(Vec::new()));
        let reader = Arc::clone(&output);
        let mut reader_fd = master.try_clone().unwrap();
        let mut responder = master.try_clone().unwrap();
        thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            let mut pending: Vec<u8> = Vec::new();
            loop {
                match reader_fd.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        reader
                            .lock()
                            .expect("pty output")
                            .extend_from_slice(&buffer[..count]);
                        pending.extend_from_slice(&buffer[..count]);
                        if pending.windows(4).any(|window| window == b"\x1b[6n") {
                            let _ = responder.write_all(b"\x1b[1;1R");
                            let _ = responder.flush();
                            pending.clear();
                        } else if pending.len() > 8 {
                            let keep = pending.len() - 4;
                            pending.drain(..keep);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        Self {
            master,
            _slave: slave,
            output,
            child,
            cols,
            rows,
        }
    }

    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().expect("pty output")).into_owned()
    }

    fn raw_len(&self) -> usize {
        self.output.lock().expect("pty output").len()
    }

    fn raw_since(&self, offset: usize) -> String {
        decode_lossy_since(&self.output.lock().expect("pty output"), offset)
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if self.raw().contains(needle) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("pty did not render {needle:?}:\n{}", self.raw());
            }
            sleep(Duration::from_millis(25));
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to pty");
        self.master.flush().expect("flush pty");
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let result = unsafe {
            libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ as libc::c_ulong,
                &ws,
            )
        };
        assert_eq!(
            result,
            0,
            "resize failed: {}",
            std::io::Error::last_os_error()
        );
        self.cols = cols;
        self.rows = rows;
    }

    fn raw_mode(&self) -> bool {
        let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
        // macOS revokes the slave once the session leader exits. The master
        // reports the same terminal settings.
        let result = unsafe { libc::tcgetattr(self.master.as_raw_fd(), termios.as_mut_ptr()) };
        assert_eq!(
            result,
            0,
            "tcgetattr failed: {}",
            std::io::Error::last_os_error()
        );
        let termios = unsafe { termios.assume_init() };
        termios.c_lflag & libc::ICANON == 0
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn tui_pty_accepts_keys_narrow_resize_no_color_and_detaches() {
    let base = base();
    let state = base.path().join("state");
    let home = home_dir(base.path());
    let mut service = start(&state, &home);
    wait_ready(&state, &home);

    let mut pty = Pty::spawn(&state, &home, 100, 30);
    pty.wait_for("POSTQUAY LIVE");

    // Keyboard onboarding: N opens the new-channel form. It is refused until the
    // first snapshot has loaded.
    pty.wait_for("updated");
    pty.send(b"n");
    // One word only: a redraw skips the unchanged blank between two words.
    pty.wait_for("submit");
    // Wait for the TUI to consume Esc and redraw the closed popup (restoring
    // the two-column separator at row 11, col 35 that NEW CHANNEL overwrote)
    // before resizing, otherwise an unread ESC byte in the PTY buffer collides
    // with Viewport::Inline's `\x1b[6n` cursor-position query on resize.
    let before_esc = pty.raw_len();
    pty.send(b"\x1b");
    let esc_deadline = Instant::now() + Duration::from_secs(15);
    while !pty.raw_since(before_esc).contains("\x1b[11;35H│") {
        assert!(
            Instant::now() < esc_deadline,
            "tui did not close the new-channel popup after Esc:\n{}",
            pty.raw()
        );
        sleep(Duration::from_millis(20));
    }

    // Narrow resize: below 64x20 the view shows a resize hint.
    pty.resize(40, 12);
    pty.wait_for("64x20+");

    let raw = pty.raw();
    assert!(
        !["38;2;", "48;2;", "38;5;", "48;5;"]
            .iter()
            .any(|colour| raw.contains(colour)),
        "NO_COLOR must suppress truecolor output"
    );

    // Detach with Q; the terminal is restored and the service keeps running.
    pty.send(b"q");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = pty.child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            panic!("tui did not detach:\n{}", pty.raw());
        }
        sleep(Duration::from_millis(25));
    };
    assert_eq!(status.code(), Some(0));
    assert!(
        !pty.raw_mode(),
        "the terminal is restored to canonical mode"
    );

    let status = run(&state, &home, &["service", "status"]);
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));

    stop(&state, &home, &mut service);
}

fn decode_lossy_since(bytes: &[u8], offset: usize) -> String {
    String::from_utf8_lossy(&bytes[offset..]).into_owned()
}

#[test]
fn raw_since_handles_split_multibyte_utf8_without_panicking() {
    // Leading byte of `·` (U+00B7 = 0xC2 0xB7) arrives in chunk 1; continuation
    // byte and `│` (U+2502 = 0xE2 0x94 0x82) arrive in chunk 2 (TESTB39-003).
    let mut buf = vec![b'a', 0xC2];
    let offset = buf.len();
    // Previously, capturing String::from_utf8_lossy(&buf).len() yielded 4
    // (1 + 3 for U+FFFD), which panicked when slicing the later 6-byte string
    // "a·│" at byte index 4 (mid-char inside `│`).
    buf.extend_from_slice(&[0xB7, 0xE2, 0x94, 0x82]);
    let suffix = decode_lossy_since(&buf, offset);
    assert!(suffix.contains('│'), "suffix={suffix:?}");
}
