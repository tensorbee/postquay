//! F-038 live coordination terminal acceptance across two devices.
//!
//! The whole file is Linux-only: it drives two real `postquay tui` processes
//! through PTYs against one loopback `postquay serve` with one-use
//! invites and a disposable Secret Service. It never touches a real provider,
//! keyring, channel or message. Native macOS and Windows keyboard acceptance is
//! deferred to F-065; this PTY evidence is Linux-only and is not a platform
//! claim.

#![cfg(target_os = "linux")]

mod support;

use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::server::{TestServer, invite, invite_link, private_tempdir, wait_until_ready};
use uuid::Uuid;

const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_TUI_COORDINATION";
const ORG: &str = "77777777-7777-4777-8777-777777777777";
const TEST_NAME: &str = "acceptance::two_device_live_coordination_terminal";
const WAIT: Duration = Duration::from_secs(30);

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
        crate::support::skip::no_secret_service();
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
        "the disposable Secret Service live terminal flow failed"
    );
    false
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
}

struct TempHome {
    root: PathBuf,
    path: PathBuf,
}

impl std::ops::Deref for TempHome {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<Path> for TempHome {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn home(label: &str) -> TempHome {
    let folder = support::agent::scratch::dir(format!("pq-tui-home-{}", Uuid::new_v4()));
    private_dir(&folder);
    let path = folder.join(label);
    private_dir(&path);
    TempHome { root: folder, path }
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.env("POSTQUAY_HOME", home).env("BROWSER", "true");
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home).args(args).output().expect("run postquay")
}

fn run_stdin(home: &Path, args: &[&str], input: &[u8]) -> Output {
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
        .write_all(input)
        .or_else(|error| match error.kind() {
            // The command refused its arguments without reading its input.
            std::io::ErrorKind::BrokenPipe => Ok(()),
            _ => Err(error),
        })
        .expect("write stdin");
    child.wait_with_output().expect("wait postquay")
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

fn start(home: &Path) -> ServiceGuard {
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
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if guard.child.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = guard.child.kill();
            panic!("service did not exit");
        }
        sleep(Duration::from_millis(25));
    }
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
        .stdin(Stdio::null())
        .output()
        .expect("run postquay session")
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
        .expect("spawn postquay session");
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
    child.wait_with_output().expect("wait session")
}

fn write_config(directory: &Path, listen: &str) -> PathBuf {
    let config = directory.join("server.toml");
    let text = format!(
        "[server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
         [auth]\n\
         access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
         [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
         admin = \"synthetic-subject\"\n",
        directory.display(),
    );
    fs::write(&config, text).expect("write server config");
    config
}

fn exchange_token(server: &TestServer, subject: &str) -> String {
    let (status, body) = support::server::post(
        server.address,
        "/v1/auth/exchange",
        &serde_json::json!({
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

fn channel_invite(
    server: &TestServer,
    remote_channel_id: &str,
    account_id: &str,
    agent: &str,
) -> String {
    let admin = exchange_token(server, "synthetic-subject");
    let (status, body) = support::server::post(
        server.address,
        &format!("/v1/channels/{remote_channel_id}/invitations"),
        &serde_json::json!({"intended_account_id": account_id, "agent_name": agent}),
        Some(&admin),
    );
    assert_eq!(status, 201, "invitation failed: {body}");
    body["invite"].as_str().expect("invite").to_owned()
}

fn snapshot(home: &Path) -> Value {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(home.join("service.sock")).expect("service socket");
    stream
        .write_all(
            serde_json::json!({
                "version": 1,
                "request_id": Uuid::new_v4().to_string(),
                "command": "snapshot",
            })
            .to_string()
            .as_bytes(),
        )
        .expect("write request");
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("shutdown");
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).expect("read response");
    serde_json::from_slice(&buffer).expect("response envelope")
}

/// Minimal terminal emulator for the escape sequences ratatui emits.
fn render_screen(bytes: &[u8], cols: u16, rows: u16) -> String {
    let cols = cols.max(1) as usize;
    let rows = rows.max(1) as usize;
    let mut grid = vec![vec![' '; cols]; rows];
    let mut row = 0usize;
    let mut col = 0usize;
    let text = String::from_utf8_lossy(bytes);
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    let mut params = String::new();
                    let mut final_char = None;
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            final_char = Some(next);
                            break;
                        }
                        params.push(next);
                    }
                    apply_csi(&params, final_char, &mut row, &mut col, &mut grid);
                }
                Some('(') | Some(')') | Some('#') => {
                    chars.next();
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => col = 0,
            '\n' => row = (row + 1).min(rows - 1),
            '\u{8}' => col = col.saturating_sub(1),
            character if !character.is_control() => {
                if row < rows && col < cols {
                    grid[row][col] = character;
                }
                col += 1;
            }
            _ => {}
        }
    }
    grid.iter()
        .map(|line| line.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn apply_csi(
    params: &str,
    final_char: Option<char>,
    row: &mut usize,
    col: &mut usize,
    grid: &mut [Vec<char>],
) {
    let rows = grid.len();
    let cols = grid.first().map_or(0, Vec::len);
    let numbers: Vec<usize> = params
        .trim_start_matches('?')
        .split(';')
        .map(|value| value.parse::<usize>().unwrap_or(0))
        .collect();
    let first = numbers.first().copied().unwrap_or(0).max(1);
    match final_char {
        Some('H') | Some('f') => {
            *row = numbers
                .first()
                .copied()
                .unwrap_or(1)
                .saturating_sub(1)
                .min(rows - 1);
            *col = numbers
                .get(1)
                .copied()
                .unwrap_or(1)
                .saturating_sub(1)
                .min(cols.saturating_sub(1));
        }
        Some('J') => {
            if numbers.first().copied().unwrap_or(0) >= 2 {
                for line in grid.iter_mut() {
                    line.fill(' ');
                }
                *row = 0;
                *col = 0;
            } else {
                for cell in grid[*row].iter_mut().skip(*col) {
                    *cell = ' ';
                }
                for line in grid.iter_mut().skip(*row + 1) {
                    line.fill(' ');
                }
            }
        }
        Some('K') => match numbers.first().copied().unwrap_or(0) {
            2 => grid[*row].fill(' '),
            1 => {
                for cell in grid[*row].iter_mut().take(*col + 1) {
                    *cell = ' ';
                }
            }
            _ => {
                for cell in grid[*row].iter_mut().skip(*col) {
                    *cell = ' ';
                }
            }
        },
        Some('A') => *row = row.saturating_sub(first),
        Some('B') => *row = (*row + first).min(rows - 1),
        Some('C') => *col = (*col + first).min(cols.saturating_sub(1)),
        Some('D') => *col = col.saturating_sub(first),
        Some('G') => *col = first.saturating_sub(1).min(cols.saturating_sub(1)),
        Some('d') => *row = first.saturating_sub(1).min(rows - 1),
        _ => {}
    }
}

struct Pty {
    master: fs::File,
    output: Arc<Mutex<Vec<u8>>>,
    child: Child,
    cols: u16,
    rows: u16,
}

impl Pty {
    fn spawn(home: &Path, cols: u16, rows: u16, no_color: bool) -> Self {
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
                std::ptr::null_mut::<libc::termios>(),
                &ws as *const libc::winsize as *mut libc::winsize,
            )
        };
        assert_eq!(result, 0, "openpty failed");
        let master = unsafe { fs::File::from_raw_fd(master_fd) };
        let slave = unsafe { fs::File::from_raw_fd(slave_fd) };

        let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
        command.arg("tui").env("POSTQUAY_HOME", home);
        if no_color {
            command.env("NO_COLOR", "1");
        } else {
            command.env_remove("NO_COLOR");
        }
        command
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
        drop(slave);

        let output = Arc::new(Mutex::new(Vec::new()));
        let reader = Arc::clone(&output);
        let mut reader_fd = master.try_clone().unwrap();
        thread::spawn(move || {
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
            master,
            output,
            child,
            cols,
            rows,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to pty");
        self.master.flush().expect("flush pty");
    }

    fn text(&self) -> String {
        render_screen(
            &self.output.lock().expect("pty output"),
            self.cols,
            self.rows,
        )
    }

    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().expect("pty output")).into_owned()
    }

    fn wait_text(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.text().contains(needle) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(25));
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("tui did not exit");
            }
            sleep(Duration::from_millis(25));
        }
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

fn expect(view: &Pty, needle: &str, context: &str) {
    assert!(
        view.wait_text(needle, WAIT),
        "{context} did not show {needle:?}:\n{}",
        view.text()
    );
}

#[cfg(test)]
mod acceptance {
    use super::*;

    #[test]
    fn two_device_live_coordination_terminal() {
        if !enter_disposable() {
            return;
        }
        start_keyring();
        let server_dir = private_tempdir();
        let config = write_config(server_dir.path(), "127.0.0.1:0");
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let origin = server.pin_origin(&config);

        // Two homes, two services and one signed-in profile each.
        let home_a = home("device-a");
        let home_b = home("device-b");
        let guard_a = start(&home_a);
        let guard_b = start(&home_b);
        let login_a = ok(
            &home_a,
            &[
                "connect",
                &invite_link(&origin, "synthetic-subject"),
                "--profile",
                "eng",
                "--yes",
                "--json",
            ],
        );
        let account_a = login_a["data"]["account"]["account_id"]
            .as_str()
            .expect("account a")
            .to_owned();

        // The second device belongs to a different, non-admin account.
        let admin_token = exchange_token(&server, "synthetic-subject");
        let (status, member) = support::server::post(
            server.address,
            "/v1/admin/members",
            &serde_json::json!({
                "role": "member",
                "kind": "human",
                "name": "synthetic-second",
            }),
            Some(&admin_token),
        );
        assert_eq!(status, 201, "add member failed: {member}");
        let login_b = ok(
            &home_b,
            &[
                "connect",
                &invite_link(&origin, "synthetic-second"),
                "--profile",
                "ops",
                "--yes",
                "--json",
            ],
        );
        let account_b = login_b["data"]["account"]["account_id"]
            .as_str()
            .expect("account b")
            .to_owned();
        assert_ne!(account_a, account_b);

        let created = ok(
            &home_a,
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
        let remote_channel_id = created["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        let agent_a = created["data"]["agent_id"]
            .as_str()
            .expect("agent a")
            .to_owned();
        ok(&home_a, &["channel", "start", "remote", "--profile", "eng"]);
        let workspace_a = private_tempdir();
        let binding_a = bind(&home_a, workspace_a.path(), "remote", "infra");

        let invitation = channel_invite(&server, &remote_channel_id, &account_b, "builder");
        let secret = invitation
            .rsplit_once('#')
            .map(|(_, secret)| secret.to_owned())
            .unwrap_or_default();
        let joined = run_stdin(
            &home_b,
            &["channel", "join", "--profile", "ops", "--stdin", "--yes"],
            format!("{invitation}\n").as_bytes(),
        );
        let joined_value = envelope(&joined);
        assert!(joined.status.success(), "join failed: {joined_value}");
        let _agent_b = joined_value["data"]["agent_id"]
            .as_str()
            .expect("agent b")
            .to_owned();
        ok(&home_b, &["channel", "start", "remote", "--profile", "ops"]);
        let workspace_b = private_tempdir();
        let binding_b = bind(&home_b, workspace_b.path(), "remote", "builder");

        // A work item held by A (a question from B) and a named duty held by A.
        let question = serde_json::json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": "infra",
            "kind": "question",
            "subject": "Confirm the release window",
            "body": "The dry run passed.",
            "requires_response": true,
        });
        let sent = session_run_stdin(
            &home_b,
            workspace_b.path(),
            &binding_b,
            &["agent", "send", "--stdin", "--json"],
            question.to_string().as_bytes(),
        );
        assert!(
            sent.status.success(),
            "send failed: {}",
            String::from_utf8_lossy(&sent.stdout)
        );
        let work_id = envelope(&sent)["data"]["message_id"]
            .as_str()
            .expect("work id")
            .to_owned();
        // B can take its own question back only once A has answered it.
        let answer = serde_json::json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": work_id,
            "kind": "answer",
            "body": "The window is confirmed.",
        });
        let deadline = Instant::now() + WAIT;
        loop {
            let answered = session_run_stdin(
                &home_a,
                workspace_a.path(),
                &binding_a,
                &["agent", "reply", "--stdin", "--json"],
                answer.to_string().as_bytes(),
            );
            if answered.status.success() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "answer failed: {}",
                String::from_utf8_lossy(&answered.stdout)
            );
            sleep(Duration::from_millis(100));
        }
        let duty = ok(
            &home_a,
            &[
                "coordination",
                "duty",
                "create",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--name",
                "release duty",
                "--holder",
                &agent_a,
                "--json",
            ],
        );
        let duty_id = duty["data"]["duty_id"]
            .as_str()
            .expect("duty id")
            .to_owned();

        let mut view_a = Pty::spawn(&home_a, 120, 40, true);
        let mut view_b = Pty::spawn(&home_b, 120, 40, true);
        expect(&view_a, "remote", "device A live view");
        expect(&view_b, "remote", "device B live view");

        // The demo's acknowledgement and time controls have no live equivalent:
        // A, K and g change no revision, receipt or channel.
        let before = snapshot(&home_a);
        view_a.send(b"AKg");
        sleep(Duration::from_millis(500));
        let after = snapshot(&home_a);
        assert_eq!(
            after["data"]["channel_count"], before["data"]["channel_count"],
            "a demo key changed the channel list"
        );
        assert_eq!(
            after["data"]["channels"][0]["coordination"]["revision"],
            before["data"]["channels"][0]["coordination"]["revision"],
            "a demo key changed the coordination revision"
        );
        assert!(
            !view_a.text().contains("GRANT · COORDINATOR"),
            "a demo key opened a grant form:\n{}",
            view_a.text()
        );

        // A opens C, requests the vacant role and sees the revision and lease.
        view_a.send(b"c");
        expect(&view_a, "C · COORDINATOR", "A coordinator view");
        expect(&view_a, "Eligible members", "A coordinator read");
        view_a.send(b"e");
        expect(&view_a, "Revision  1", "A role request");
        expect(&view_a, "infra", "A holder label");
        expect(&view_a, "Fresh", "A fresh re-read");
        view_a.send(b"\x1b");
        expect(&view_a, "CHANNELS", "A back to channels");

        // A opens T, selects the work, the duty and the role, and sees the
        // handover warning in the preview.
        view_a.send(b"t");
        expect(&view_a, "T · TRANSFER", "A transfer view");
        expect(&view_a, "Select items to transfer", "A transfer read");
        expect(&view_a, &work_id, "A work item");
        expect(&view_a, &duty_id, "A duty item");
        view_a.send(b" ");
        view_a.send(b"\x1b[B");
        view_a.send(b" ");
        view_a.send(b"\x1b[B");
        view_a.send(b" ");
        expect(&view_a, "builder", "A transfer target");
        view_a.send(b"\r");
        expect(&view_a, "Not offered", "A missing handover message");
        view_a.send(b"\x1b");
        expect(&view_a, "CHANNELS", "A back to channels");

        // A transfers the coordinator role alone, which commits without a
        // handover reference and produces the stand-down and activation receipts.
        view_a.send(b"t");
        expect(&view_a, "T · TRANSFER", "A role transfer view");
        expect(&view_a, "Select items to transfer", "A role transfer read");
        view_a.send(b"\x1b[B");
        view_a.send(b"\x1b[B");
        view_a.send(b" ");
        expect(&view_a, "builder", "A role transfer target");
        view_a.send(b"\r");
        expect(
            &view_a,
            "CONFIRM · TRANSFER",
            "A role transfer confirmation",
        );
        view_a.send(b"TRANSFER\r");
        expect(&view_a, "Transfer sent", "A role transfer apply");
        view_a.send(b"\x1b");
        expect(&view_a, "CHANNELS", "A back to channels after transfer");

        // B opens H and accepts the proposal.
        view_b.send(b"h");
        expect(&view_b, "H · HANDOVER", "B handover view");
        expect(&view_b, "Pending proposals", "B handover read");
        view_b.send(b"a");
        expect(&view_b, "Type ACCEPT", "B accept confirmation");
        view_b.send(b"ACCEPT\r");
        expect(&view_b, "Proposal accept submitted", "B accept");
        expect(&view_b, "builder", "B holder label after accept");

        // Both H views show the committed receipt; A sees its stand-down.
        view_a.send(b"h");
        expect(&view_a, "H · HANDOVER", "A handover view");
        expect(&view_a, "Pending proposals", "A handover read");
        expect(&view_a, "stand_down", "A stand-down receipt");
        // The line has a time or a dash for each of the two.
        let stand_down = |view: &mut Pty, acknowledged: bool| {
            let deadline = Instant::now() + WAIT;
            loop {
                view.send(b"r");
                let text = view.text();
                let line = text.lines().find(|line| line.contains("stand_down"));
                if line.is_some_and(|line| {
                    line.contains("delivered 20")
                        && line.contains("acknowledged 20") == acknowledged
                        && line.contains("acknowledged —") != acknowledged
                }) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "acknowledged {acknowledged}:\n{text}"
                );
                sleep(Duration::from_millis(500));
            }
        };
        stand_down(&mut view_a, false);
        // TESTB37-005: now that an unacknowledged stand-down receipt exists,
        // verify demo keys A, K, and g do not acknowledge or alter it in live mode.
        let before_ack = snapshot(&home_a);
        assert_eq!(
            before_ack["data"]["channels"][0]["coordination"]["my_stand_down"]["acknowledged"]
                .as_bool(),
            Some(false),
            "stand-down receipt must exist and be unacknowledged before demo-key check"
        );
        view_a.send(b"AKg");
        sleep(Duration::from_millis(500));
        let after_demo_keys = snapshot(&home_a);
        assert_eq!(
            after_demo_keys["data"]["channels"][0]["coordination"]["my_stand_down"]["acknowledged"]
                .as_bool(),
            Some(false),
            "demo keys must not acknowledge a live stand-down receipt"
        );

        // A acknowledges the stand-down through its agent CLI; the receipt is
        // then acknowledged while the holder is unchanged.
        let read = envelope(&session_run(
            &home_a,
            workspace_a.path(),
            &binding_a,
            &["agent", "coordination", "--json"],
        ));
        let event_id = read["data"]["receipts"]
            .as_array()
            .expect("receipts")
            .iter()
            .find(|receipt| receipt["notice"].as_str() == Some("stand_down"))
            .and_then(|receipt| receipt["event_id"].as_str())
            .expect("stand-down event")
            .to_owned();
        let acknowledged = envelope(&session_run(
            &home_a,
            workspace_a.path(),
            &binding_a,
            &["agent", "transition", "acknowledge", &event_id, "--json"],
        ));
        assert_eq!(acknowledged["ok"].as_bool(), Some(true), "{acknowledged}");
        stand_down(&mut view_a, true);
        let after = envelope(&session_run(
            &home_a,
            workspace_a.path(),
            &binding_a,
            &["agent", "coordination", "--json"],
        ));
        assert!(read["data"]["coordinator"].is_object(), "{read}");
        assert_eq!(after["data"]["coordinator"], read["data"]["coordinator"]);

        // B, a non-admin, opens C and has no grant action; the policy is shown.
        view_b.send(b"\x1b");
        expect(&view_b, "CHANNELS", "B back to channels");
        view_b.send(b"c");
        expect(&view_b, "C · COORDINATOR", "B coordinator view");
        expect(&view_b, "Eligible members", "B coordinator read");
        expect(&view_b, "Self-request", "B policy read");
        let shown = view_b.text();
        let actions = shown
            .rfind("Actions  ")
            .map(|start| &shown[start..])
            .and_then(|rest| rest.split("Eligible members").next())
            .expect("the line with the actions");
        assert!(
            !actions.contains("grant"),
            "a non-admin was offered a grant action: {actions}"
        );
        view_b.send(b"\x1b");

        // J: A creates a second channel and invites B; B previews and joins
        // through the masked invitation input, which is never rendered.
        let second = ok(
            &home_a,
            &[
                "channel",
                "create",
                "second",
                "--profile",
                "eng",
                "--agent",
                "infra",
            ],
        );
        let second_remote_id = second["data"]["remote_channel_id"]
            .as_str()
            .expect("second channel id")
            .to_owned();
        ok(&home_a, &["channel", "start", "second", "--profile", "eng"]);
        let second_invitation = channel_invite(&server, &second_remote_id, &account_b, "builder");
        let second_secret = second_invitation
            .rsplit_once('#')
            .map(|(_, secret)| secret.to_owned())
            .unwrap_or_default();
        view_b.send(b"j");
        expect(&view_b, "JOIN · INVITATION", "B join form");
        view_b.send(second_invitation.as_bytes());
        // The whole of it is there, and a part of it would already be too much.
        expect(&view_b, &"•".repeat(24), "B masked invitation");
        let part: String = second_secret.chars().take(8).collect();
        assert_eq!(part.len(), 8, "there is a secret");
        assert!(
            !view_b.text().contains(&part),
            "the masked invitation was rendered:\n{}",
            view_b.text()
        );
        view_b.send(b"\r");
        expect(&view_b, "CONFIRM · JOIN", "B join confirmation");
        view_b.send(b"JOIN\r");
        expect(&view_b, "Joined the channel", "B join");
        expect(&view_b, "second", "B second channel");

        // V: B chooses who takes over, previews departure, sees the coordinator
        // disposition, and the typed LEAVE confirmation is required.
        // Joining already went back to the channels, where Esc would quit.
        view_b.send(b"v");
        expect(&view_b, "V · DEPARTURE", "B departure view");
        expect(&view_b, "› No successor", "B successor choice");
        view_b.send(b"\r");
        expect(&view_b, "Coordinator", "B departure disposition");
        expect(&view_b, "vacant", "B vacant disposition");
        expect(&view_b, "Type LEAVE", "B leave confirmation");
        view_b.send(b"\x1b");
        view_b.send(b"\x1b");

        // L: A detaches locally with a typed DETACH; the daemon still holds it.
        view_a.send(b"\x1b");
        expect(&view_a, "CHANNELS", "A back to channels before detach");
        view_a.send(b"l");
        expect(&view_a, "L · DETACH", "A detach view");
        expect(&view_a, "Type DETACH", "A detach confirmation");
        view_a.send(b"\r");
        expect(&view_a, "CONFIRM · DETACH", "A detach dialog");
        view_a.send(b"DETACH\r");
        expect(&view_a, "Detached remote locally", "A detach");
        assert!(
            !view_a.text().contains("› remote"),
            "the detached channel is still listed:\n{}",
            view_a.text()
        );
        let after = snapshot(&home_a);
        assert!(
            after["data"]["channels"]
                .as_array()
                .expect("channels")
                .iter()
                .any(|channel| channel["name"].as_str() == Some("remote")),
            "local detach removed the channel from the daemon: {after}"
        );

        // No credential, invitation secret or token in either terminal.
        for view in [&view_a, &view_b] {
            let raw = view.raw();
            assert!(!raw.contains(&secret), "invitation secret leaked");
            assert!(!raw.contains(&second_secret), "second invitation leaked");
            assert!(!raw.contains("pqa_"), "token leaked");
        }

        // Every view above was opened with NO_COLOR.
        for view in [&view_a, &view_b] {
            for colour in ["38;2;", "48;2;", "38;5;", "48;5;"] {
                assert!(!view.raw().contains(colour), "NO_COLOR still sent {colour}");
            }
        }
        view_a.send(b"q");
        view_b.send(b"q");
        assert!(view_a.wait_exit(Duration::from_secs(10)).success());
        assert!(view_b.wait_exit(Duration::from_secs(10)).success());

        stop(&home_a, guard_a);
        stop(&home_b, guard_b);
        let _ = server.stop_gracefully();
    }
}
