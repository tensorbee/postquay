//! F-022 profile and channel registry end-to-end tests.
//!
//! The automated suite never touches the developer keyring. The single test
//! re-execs itself inside a disposable `dbus-run-session` with a temporary
//! `HOME`, `XDG_*` and a `gnome-keyring-daemon` instance. When those tools are
//! absent it prints `SKIPPED: no disposable Secret Service` and passes; it never
//! silently passes. It drives the real `postquay` binary against the real
//! `postquay serve` binary and one-use invites. No real provider,
//! keyring, host or channel is involved.

#![cfg(target_os = "linux")]

mod support;

use serde_json::{Value, json};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::FromRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::server::{
    TestServer, get, invite, invite_link, post, private_tempdir, wait_until_ready,
};
use uuid::Uuid;

const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE";
const TEST_NAME: &str = "profiles_and_channels_end_to_end";
const ORG_A: &str = "11111111-1111-4111-8111-111111111111";
const ORG_B: &str = "22222222-2222-4222-8222-222222222222";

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

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).expect("create directory");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
}

#[test]
fn profiles_and_channels_end_to_end() {
    if std::env::var_os(ENV_MARKER).is_none() {
        if !tools_available() {
            crate::support::skip::no_secret_service();
            return;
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
            "the disposable Secret Service profile flow failed"
        );
        return;
    }
    run_flow();
}

struct ServiceGuard {
    child: Child,
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn server_config(directory: &Path) -> String {
    format!(
        "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n\
         [auth]\n\
         access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
         [[organisations]]\nid = \"{ORG_A}\"\nname = \"Engineering\"\n\
         admin = \"synthetic-subject\"\n\
         [[organisations]]\nid = \"{ORG_B}\"\nname = \"Operations\"\n\
         admin = \"subject-b\"\n",
        directory.display()
    )
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.env("POSTQUAY_HOME", home).env("BROWSER", "true");
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home).args(args).output().expect("run postquay")
}

fn run_stdin(home: &Path, args: &[&str], input: &str) -> Output {
    let mut child = command(home)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn postquay");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .or_else(|error| match error.kind() {
            // The command refused its arguments without reading its input.
            std::io::ErrorKind::BrokenPipe => Ok(()),
            _ => Err(error),
        })
        .expect("write stdin");
    child.wait_with_output().expect("wait for postquay")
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

fn session_run(home: &Path, cwd: &Path, binding: &str, args: &[&str]) -> Output {
    command(home)
        .current_dir(cwd)
        .args(session_args(binding, args))
        .output()
        .expect("run session")
}

fn session_run_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    let mut child = command(home)
        .current_dir(cwd)
        .args(session_args(binding, args))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn session");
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
    child.wait_with_output().expect("wait for session")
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

fn start_daemon(home: &Path) -> ServiceGuard {
    let child = command(home)
        .args(["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service");
    let guard = ServiceGuard { child };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run(home, &["service", "status"]);
        let value = envelope(&output);
        if value["data"]["state"].as_str() == Some("running") {
            return guard;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready: {value}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn exchange_token(server: &TestServer, subject: &str) -> String {
    let (status, body) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "invite": invite(server.address, subject, None),
            "device": {"hostname_label": "synthetic-admin", "platform": "linux"},
        }),
        None,
    );
    assert_eq!(status, 200, "admin exchange failed: {body}");
    body["access_token"]
        .as_str()
        .expect("admin access token")
        .to_owned()
}

fn channel<'a>(value: &'a Value, name: &str, profile: Option<&str>) -> &'a Value {
    value["data"]["channels"]
        .as_array()
        .expect("channels")
        .iter()
        .find(|channel| {
            channel["name"].as_str() == Some(name) && channel["profile"].as_str() == profile
        })
        .unwrap_or_else(|| panic!("channel {name:?} under {profile:?} not found in {value}"))
}

fn profile<'a>(value: &'a Value, name: &str) -> &'a Value {
    value["data"]["profiles"]
        .as_array()
        .expect("profiles")
        .iter()
        .find(|profile| profile["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("profile {name:?} not found in {value}"))
}

fn snapshot(home: &Path) -> Value {
    let mut stream = UnixStream::connect(home.join("service.sock")).expect("service socket");
    let request = json!({
        "version": 1,
        "request_id": Uuid::new_v4().to_string(),
        "command": "snapshot",
    });
    stream
        .write_all(request.to_string().as_bytes())
        .expect("write snapshot request");
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("finish snapshot request");
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).expect("read snapshot");
    serde_json::from_slice(&buffer).expect("snapshot envelope")
}

struct PtyRun {
    master: Option<File>,
    output: Arc<Mutex<Vec<u8>>>,
    child: Child,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl PtyRun {
    fn spawn(home: &Path, args: &[&str]) -> Self {
        let mut master_fd: libc::c_int = 0;
        let mut slave_fd: libc::c_int = 0;
        let ws = libc::winsize {
            ws_row: 24,
            ws_col: 100,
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
            .args(args)
            .env("POSTQUAY_HOME", home)
            .env("BROWSER", "true")
            .stdin(Stdio::from(slave.try_clone().expect("pty stdin")))
            .stdout(Stdio::from(slave.try_clone().expect("pty stdout")))
            .stderr(Stdio::from(slave.try_clone().expect("pty stderr")));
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
        let child = command.spawn().expect("spawn pty command");
        drop(command);
        drop(slave);
        let output = Arc::new(Mutex::new(Vec::new()));
        let reader = Arc::clone(&output);
        let mut reader_fd = master.try_clone().expect("pty reader");
        let handle = std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            loop {
                match reader_fd.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => reader
                        .lock()
                        .expect("pty output")
                        .extend_from_slice(&buffer[..count]),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        Self {
            master: Some(master),
            output,
            child,
            reader: Some(handle),
        }
    }

    fn wait_for(&self, needle: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let text =
                String::from_utf8_lossy(&self.output.lock().expect("pty output")).into_owned();
            if text.contains(needle) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn send(&mut self, bytes: &str) {
        let master = self.master.as_mut().expect("pty master");
        master.write_all(bytes.as_bytes()).expect("write to pty");
        master.flush().expect("flush pty");
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().expect("pty output")).into_owned()
    }

    fn finish(mut self) -> (std::process::ExitStatus, String) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("poll pty command") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                self.master.take();
                if let Some(handle) = self.reader.take() {
                    let _ = handle.join();
                }
                panic!(
                    "pty command timed out after 60s; captured output: {}",
                    self.text()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // Close the master write handle and wait for the reader thread to
        // drain all trailing PTY bytes before inspecting captured output
        // (TESTB43-001).
        self.master.take();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        let text = String::from_utf8_lossy(&self.output.lock().expect("pty output")).into_owned();
        (status, text)
    }
}

impl Drop for PtyRun {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.master.take();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

fn run_flow() {
    // Start a disposable Secret Service in this dbus session.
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
    let status = keyring.wait().expect("wait for gnome-keyring-daemon");
    assert!(status.success(), "gnome-keyring-daemon failed to start");
    std::thread::sleep(Duration::from_millis(500));

    let server_dir = private_tempdir();
    let config_path = server_dir.path().join("server.toml");
    std::fs::write(&config_path, server_config(server_dir.path())).expect("write server config");
    let server = TestServer::start(&config_path, server_dir);
    wait_until_ready(server.address);
    let origin = server.pin_origin(&config_path);

    let home = private_tempdir();
    let _daemon = start_daemon(home.path());

    let mut outputs: Vec<String> = Vec::new();

    // Two profiles on the same account and organisation, each its own device.
    let eng_login = run(
        home.path(),
        &[
            "connect",
            &invite_link(&origin, "synthetic-subject"),
            "--profile",
            "eng",
            "--yes",
            "--json",
        ],
    );
    let eng = envelope(&eng_login);
    assert!(
        eng_login.status.success(),
        "eng login failed: {eng} stderr={}",
        String::from_utf8_lossy(&eng_login.stderr)
    );
    outputs.push(String::from_utf8_lossy(&eng_login.stdout).into_owned());
    outputs.push(String::from_utf8_lossy(&eng_login.stderr).into_owned());
    let eng_profile_id = eng["data"]["profile_id"]
        .as_str()
        .expect("eng id")
        .to_owned();
    let eng_device_id = eng["data"]["device"]["device_id"]
        .as_str()
        .expect("eng device")
        .to_owned();
    let eng_account_id = eng["data"]["account"]["account_id"]
        .as_str()
        .expect("eng account")
        .to_owned();

    let ops_login = run(
        home.path(),
        &[
            "connect",
            &invite_link(&origin, "synthetic-subject"),
            "--profile",
            "ops",
            "--yes",
            "--json",
        ],
    );
    let ops = envelope(&ops_login);
    assert!(
        ops_login.status.success(),
        "ops login failed: {ops} stderr={}",
        String::from_utf8_lossy(&ops_login.stderr)
    );
    outputs.push(String::from_utf8_lossy(&ops_login.stdout).into_owned());
    outputs.push(String::from_utf8_lossy(&ops_login.stderr).into_owned());
    let ops_profile_id = ops["data"]["profile_id"]
        .as_str()
        .expect("ops id")
        .to_owned();
    let ops_account_id = ops["data"]["account"]["account_id"]
        .as_str()
        .expect("ops account")
        .to_owned();
    assert_eq!(eng_account_id, ops_account_id);

    // A local project keeps running while a remote project joins.
    ok(
        home.path(),
        &["channel", "create", "local", "--agent", "infra"],
    );
    ok(home.path(), &["channel", "start", "local"]);

    let eng_channel = ok(
        home.path(),
        &[
            "channel",
            "create",
            "eng-remote",
            "--profile",
            "eng",
            "--agent",
            "infra",
        ],
    );
    let eng_remote_id = eng_channel["data"]["remote_channel_id"]
        .as_str()
        .expect("remote channel id")
        .to_owned();
    assert_eq!(
        eng_channel["data"]["profile_id"].as_str(),
        Some(eng_profile_id.as_str())
    );
    assert_eq!(eng_channel["data"]["observed"].as_str(), Some("stopped"));
    ok(
        home.path(),
        &["channel", "start", "eng-remote", "--profile", "eng"],
    );
    ok(
        home.path(),
        &[
            "channel",
            "create",
            "ops-remote",
            "--profile",
            "ops",
            "--agent",
            "infra",
        ],
    );
    ok(
        home.path(),
        &["channel", "start", "ops-remote", "--profile", "ops"],
    );

    // Invite ops to eng's private channel through the server admin route.
    let admin_token = exchange_token(&server, "synthetic-subject");
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{eng_remote_id}/invitations"),
        &json!({"intended_account_id": ops_account_id, "agent_name": "builder"}),
        Some(&admin_token),
    );
    assert_eq!(status, 201, "invitation creation failed: {invitation}");
    let invite = invitation["invite"].as_str().expect("invite").to_owned();
    assert!(
        invite.starts_with(&format!("postquay://{origin}/join/")),
        "{invite}"
    );
    let invite_secret = invite.rsplit_once('#').expect("fragment").1.to_owned();

    let join = run_stdin(
        home.path(),
        &["channel", "join", "--profile", "ops", "--stdin", "--yes"],
        &format!("{invite}\n"),
    );
    let joined = envelope(&join);
    assert!(
        join.status.success(),
        "join failed: {joined} stderr={}",
        String::from_utf8_lossy(&join.stderr)
    );
    outputs.push(String::from_utf8_lossy(&join.stdout).into_owned());
    outputs.push(String::from_utf8_lossy(&join.stderr).into_owned());
    assert_eq!(
        joined["data"]["remote_channel_id"].as_str(),
        Some(eng_remote_id.as_str())
    );
    assert_eq!(
        joined["data"]["profile_id"].as_str(),
        Some(ops_profile_id.as_str())
    );
    assert_eq!(joined["data"]["channel"].as_str(), Some("eng-remote"));
    assert!(
        joined["data"]["visible_from_seq"].as_i64().unwrap_or(0) >= 1,
        "{joined}"
    );
    assert!(!String::from_utf8_lossy(&join.stdout).contains(&invite_secret));
    assert!(!String::from_utf8_lossy(&join.stderr).contains(&invite_secret));

    // The masked terminal path reads the invitation without echo and asks for
    // confirmation before redeeming.
    let eng_pty = ok(
        home.path(),
        &[
            "channel",
            "create",
            "eng-pty",
            "--profile",
            "eng",
            "--agent",
            "infra",
        ],
    );
    let eng_pty_id = eng_pty["data"]["remote_channel_id"]
        .as_str()
        .expect("pty remote channel id")
        .to_owned();
    let (status, pty_invitation) = post(
        server.address,
        &format!("/v1/channels/{eng_pty_id}/invitations"),
        &json!({"intended_account_id": ops_account_id, "agent_name": "builder"}),
        Some(&admin_token),
    );
    assert_eq!(status, 201, "pty invitation failed: {pty_invitation}");
    let pty_invite = pty_invitation["invite"]
        .as_str()
        .expect("pty invite")
        .to_owned();
    let pty_secret = pty_invite.rsplit_once('#').expect("fragment").1.to_owned();
    let mut pty = PtyRun::spawn(home.path(), &["channel", "join", "--profile", "ops"]);
    assert!(
        pty.wait_for("Invitation (input is hidden):"),
        "masked invitation prompt did not appear"
    );
    // Let raw mode take effect before typing; enabling raw mode flushes any
    // input queued under the previous terminal settings.
    std::thread::sleep(Duration::from_millis(250));
    pty.send(&format!("{pty_invite}\r"));
    assert!(
        pty.wait_for("Join this channel? [y/N]"),
        "confirmation prompt did not appear: {}",
        pty.text()
    );
    pty.send("y\n");
    let (pty_status, pty_text) = pty.finish();
    assert!(pty_status.success(), "pty join failed: {pty_text}");
    assert!(
        !pty_text.contains(&pty_secret),
        "masked invitation was echoed"
    );
    outputs.push(pty_text);
    let listed_after_pty = ok(home.path(), &["channel", "list", "--all"]);
    let pty_row = channel(&listed_after_pty, "eng-pty", Some("ops"));
    assert_eq!(
        pty_row["remote_channel_id"].as_str(),
        Some(eng_pty_id.as_str())
    );

    let listed = ok(home.path(), &["channel", "list", "--all"]);
    let local = channel(&listed, "local", None);
    assert_eq!(local["desired"].as_str(), Some("running"));
    assert_eq!(local["observed"].as_str(), Some("running"));
    let eng_row = channel(&listed, "eng-remote", Some("eng"));
    assert_eq!(
        eng_row["remote_channel_id"].as_str(),
        Some(eng_remote_id.as_str())
    );
    let joined_row = channel(&listed, "eng-remote", Some("ops"));
    assert_eq!(
        joined_row["remote_channel_id"].as_str(),
        Some(eng_remote_id.as_str())
    );
    assert_eq!(joined_row["desired"].as_str(), Some("stopped"));
    assert_eq!(
        profile(&listed, "eng")["connection"].as_str(),
        Some("online")
    );
    assert_eq!(
        profile(&listed, "ops")["connection"].as_str(),
        Some("online")
    );

    let snapshot_value = snapshot(home.path());
    let snapshot_profiles = snapshot_value["data"]["profiles"]
        .as_array()
        .unwrap_or_else(|| panic!("snapshot profiles missing: {snapshot_value}"));
    assert_eq!(snapshot_profiles.len(), 2);
    let snapshot_channels = snapshot_value["data"]["channels"]
        .as_array()
        .expect("snapshot channels");
    assert!(
        snapshot_channels
            .iter()
            .any(|channel| channel["profile"].as_str() == Some("eng")
                && channel["connection"].as_str() == Some("online"))
    );
    assert!(
        snapshot_channels
            .iter()
            .any(|channel| channel["profile"].as_str() == Some("ops"))
    );

    // The same channel name under two profiles is ambiguous without --profile.
    let ambiguous = run(home.path(), &["channel", "start", "eng-remote"]);
    let ambiguous_value = envelope(&ambiguous);
    assert_eq!(
        ambiguous_value["error"]["code"].as_str(),
        Some("ambiguous_channel")
    );
    assert_eq!(ambiguous.status.code(), Some(3));
    // Two channels have the name here, and neither is only on this computer.
    for command in ["start", "stop"] {
        let local = run(home.path(), &["channel", command, "eng-remote", "--local"]);
        assert_eq!(
            envelope(&local)["error"]["code"].as_str(),
            Some("unknown_channel")
        );
    }
    let twice = ["eng-remote", "--local", "--profile", "ops"];
    let refused = run(home.path(), &[&["channel", "stop"][..], &twice].concat());
    assert_eq!(refused.status.code(), Some(2));
    ok(
        home.path(),
        &["channel", "stop", "eng-remote", "--profile", "ops"],
    );

    // A remote bind requires an existing membership; it never invents an agent.
    let workspace = tempfile::tempdir().expect("workspace");
    let unknown_agent = run(
        home.path(),
        &[
            "bind",
            workspace.path().to_str().expect("path"),
            "--channel",
            "eng-remote",
            "--profile",
            "ops",
            "--agent",
            "nope",
        ],
    );
    assert_eq!(
        envelope(&unknown_agent)["error"]["code"].as_str(),
        Some("unknown_agent")
    );
    let ops_bound = ok(
        home.path(),
        &[
            "bind",
            workspace.path().to_str().expect("path"),
            "--channel",
            "eng-remote",
            "--profile",
            "ops",
            "--agent",
            "builder",
        ],
    );
    let ops_binding = ops_bound["data"]["binding"]
        .as_str()
        .expect("ops binding")
        .to_owned();

    let roster = ok(home.path(), &["roster", "--profile", "ops", "--json"]);
    assert!(
        roster["data"]["memberships"]
            .as_array()
            .expect("memberships")
            .iter()
            .any(|membership| membership["name"].as_str() == Some("builder")
                && membership["channel"].as_str() == Some("eng-remote"))
    );

    // Remote send/reply/receipt: the worker creates the server session, publishes
    // atomically and returns the server sequence; the receipt reconciles it.
    let eng_workspace = tempfile::tempdir().expect("eng workspace");
    let eng_bound = ok(
        home.path(),
        &[
            "bind",
            eng_workspace.path().to_str().expect("path"),
            "--channel",
            "eng-remote",
            "--profile",
            "eng",
            "--agent",
            "infra",
        ],
    );
    let eng_binding = eng_bound["data"]["binding"]
        .as_str()
        .expect("eng binding")
        .to_owned();
    let remote_operation = Uuid::new_v4().to_string();
    let remote_question = json!({
        "operation_id": remote_operation,
        "to": "builder",
        "kind": "question",
        "subject": "Remote staging window",
        "body": "Can you deploy the remote build?",
        "requires_response": true,
    });
    let sent = session_run_stdin(
        home.path(),
        eng_workspace.path(),
        &eng_binding,
        &["agent", "send", "--stdin", "--json"],
        remote_question.to_string().as_bytes(),
    );
    let sent_value = envelope(&sent);
    assert!(
        sent.status.success(),
        "remote send failed: {sent_value} stderr={}",
        String::from_utf8_lossy(&sent.stderr)
    );
    assert_eq!(sent_value["data"]["state"].as_str(), Some("accepted"));
    let remote_seq = sent_value["data"]["remote_seq"]
        .as_i64()
        .expect("remote sequence");
    assert!(remote_seq >= 1, "{sent_value}");
    assert_eq!(sent_value["data"]["replayed"].as_bool(), Some(false));
    let remote_message_id = sent_value["data"]["message_id"]
        .as_str()
        .expect("remote message id")
        .to_owned();

    let receipt = session_run(
        home.path(),
        eng_workspace.path(),
        &eng_binding,
        &["agent", "receipt", &remote_operation, "--json"],
    );
    let receipt_value = envelope(&receipt);
    assert!(receipt.status.success(), "{receipt_value}");
    assert_eq!(receipt_value["data"]["state"].as_str(), Some("accepted"));
    assert_eq!(
        receipt_value["data"]["message_id"].as_str(),
        Some(remote_message_id.as_str())
    );
    assert_eq!(
        receipt_value["data"]["remote_seq"].as_i64(),
        Some(remote_seq)
    );

    // The addressed builder answers; the server derives the thread. Ops had
    // stopped its copy earlier, so start it before the session-bound reply.
    ok(
        home.path(),
        &["channel", "start", "eng-remote", "--profile", "ops"],
    );
    let reply_operation = Uuid::new_v4().to_string();
    let remote_answer = json!({
        "operation_id": reply_operation,
        "parent_id": remote_message_id,
        "kind": "answer",
        "body": "Remote build deployed.",
        "requires_response": false,
    });
    let replied = session_run_stdin(
        home.path(),
        workspace.path(),
        &ops_binding,
        &["agent", "reply", "--stdin", "--json"],
        remote_answer.to_string().as_bytes(),
    );
    let replied_value = envelope(&replied);
    assert!(
        replied.status.success(),
        "remote reply failed: {replied_value} stderr={}",
        String::from_utf8_lossy(&replied.stderr)
    );
    assert_eq!(replied_value["data"]["state"].as_str(), Some("accepted"));
    assert_eq!(
        replied_value["data"]["operation_id"].as_str(),
        Some(reply_operation.as_str())
    );
    assert!(
        replied_value["data"]["remote_seq"]
            .as_i64()
            .is_some_and(|seq| seq >= 1)
    );
    assert!(
        replied_value["data"]["message_id"]
            .as_str()
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
    );

    // The worker's session is attributed to the caller's device and appears in
    // the server roster with the client tool label.
    let (status, remote_roster) = get(
        server.address,
        &format!("/v1/channels/{eng_remote_id}/roster"),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{remote_roster}");
    let infra_row = remote_roster["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|agent| agent["name"].as_str() == Some("infra"))
        .unwrap_or_else(|| panic!("infra roster row missing: {remote_roster}"));
    assert_eq!(infra_row["tool"].as_str(), Some("postquay"));
    assert!(
        infra_row["session_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "{infra_row}"
    );
    assert!(
        infra_row["hostname"]
            .as_str()
            .is_some_and(|host| !host.is_empty()),
        "{infra_row}"
    );
    assert_eq!(infra_row["status"].as_str(), Some("active"));

    // Revoking eng's device pauses only eng; ops and the local project keep
    // running, and eng must sign in again.
    let (status, revoked) = post(
        server.address,
        &format!("/v1/admin/devices/{eng_device_id}/revoke"),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 204, "device revoke failed: {revoked}");
    let after_revoke = ok(home.path(), &["channel", "list", "--all"]);
    let eng_row = channel(&after_revoke, "eng-remote", Some("eng"));
    assert_eq!(eng_row["desired"].as_str(), Some("running"));
    assert_eq!(eng_row["observed"].as_str(), Some("reauth_required"));
    let ops_row = channel(&after_revoke, "ops-remote", Some("ops"));
    assert_eq!(ops_row["observed"].as_str(), Some("running"));
    let local = channel(&after_revoke, "local", None);
    assert_eq!(local["observed"].as_str(), Some("running"));

    let profiles_after = ok(home.path(), &["profile", "list"]);
    assert_eq!(
        profile(&profiles_after, "eng")["observed_state"].as_str(),
        Some("reauth_required")
    );
    assert_eq!(
        profile(&profiles_after, "eng")["connection"].as_str(),
        Some("reauth_required")
    );
    assert_eq!(
        profile(&profiles_after, "ops")["observed_state"].as_str(),
        Some("connected")
    );

    // Logout accepts an already-revoked credential and keeps the profile row;
    // re-login reactivates the same profile id and resumes only its channels.
    ok(home.path(), &["profile", "logout", "--profile", "eng"]);
    let all_profiles = ok(home.path(), &["profile", "list", "--all"]);
    assert_eq!(
        profile(&all_profiles, "eng")["observed_state"].as_str(),
        Some("logged_out")
    );
    let hidden = ok(home.path(), &["profile", "list"]);
    assert!(
        hidden["data"]["profiles"]
            .as_array()
            .expect("profiles")
            .iter()
            .all(|profile| profile["name"].as_str() != Some("eng"))
    );

    let relogin = run(
        home.path(),
        &[
            "connect",
            &invite_link(&origin, "synthetic-subject"),
            "--profile",
            "eng",
            "--yes",
            "--json",
        ],
    );
    let relogin_value = envelope(&relogin);
    assert!(
        relogin.status.success(),
        "re-login failed: {relogin_value} stderr={}",
        String::from_utf8_lossy(&relogin.stderr)
    );
    outputs.push(String::from_utf8_lossy(&relogin.stdout).into_owned());
    outputs.push(String::from_utf8_lossy(&relogin.stderr).into_owned());
    assert_eq!(
        relogin_value["data"]["profile_id"].as_str(),
        Some(eng_profile_id.as_str()),
        "re-login must reactivate the same profile id"
    );

    let after_relogin = ok(home.path(), &["channel", "list", "--all"]);
    let eng_row = channel(&after_relogin, "eng-remote", Some("eng"));
    assert_eq!(eng_row["desired"].as_str(), Some("running"));
    assert_eq!(eng_row["observed"].as_str(), Some("running"));
    let ops_row = channel(&after_relogin, "ops-remote", Some("ops"));
    assert_eq!(ops_row["observed"].as_str(), Some("running"));

    // Secret sweep: no access token, refresh secret or invitation secret in any
    // captured output, the journal or the server database.
    for text in &outputs {
        for marker in ["pqa_", "pqr_", invite_secret.as_str(), pty_secret.as_str()] {
            assert!(!text.contains(marker), "secret material leaked: {marker}");
        }
    }
    let journal = support::leak::stored(&home.path().join("journal.sqlite"));
    for marker in ["pqa_", "pqr_", invite_secret.as_str(), pty_secret.as_str()] {
        assert!(
            !journal.contains(marker),
            "journal contains secret material"
        );
    }
    let database = support::leak::stored(&server.database());
    for marker in [invite_secret.as_str(), pty_secret.as_str()] {
        assert!(
            !database.contains(marker),
            "server database contains an invitation secret"
        );
    }
}
