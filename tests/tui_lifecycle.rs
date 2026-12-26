//! F-043 live lifecycle terminal acceptance through one real `postquay tui`
//! process, one loopback `postquay serve` and a disposable Secret Service.
//!
//! Linux-only: native macOS and Windows keyboard acceptance is deferred to
//! F-065. Synthetic accounts, an in-process OIDC issuer and disposable
//! databases only. The purge deadline is moved only by editing a stopped
//! server's SQLite fixture (S7-R11); no production clock hook exists.

#![cfg(target_os = "linux")]

mod support;

use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::oidc::TestIssuer;
use support::server::{TestServer, private_tempdir, wait_until_ready};
use uuid::Uuid;

const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_TUI_LIFECYCLE";
const TEST_NAME: &str = "acceptance::live_lifecycle_terminal_requires_typed_phrases";
const ORG: &str = "55555555-5555-4555-8555-555555555556";
const WAIT: Duration = Duration::from_secs(30);
const STALE_WAIT: Duration = Duration::from_secs(45);
const BODY_MARKER: &str = "Synthetic lifecycle preview body marker";
const SUBJECT_MARKER: &str = "lifecycle subject marker";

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
        "the disposable Secret Service live lifecycle flow failed"
    );
    false
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
}

fn home() -> PathBuf {
    let path = private_tempdir().keep().join("lifecycle");
    private_dir(&path);
    path
}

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
    let deadline = Instant::now() + Duration::from_secs(20);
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

fn exchange_token(issuer: &TestIssuer, server: &TestServer, subject: &str, nonce: &str) -> String {
    let token = issuer.browser_token(subject, nonce);
    let (status, body) = support::server::post(
        server.address,
        "/v1/auth/exchange",
        &serde_json::json!({
            "id_token": token,
            "flow": "browser",
            "nonce": nonce,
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

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
    listener.local_addr().expect("local address").port()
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

fn restart_with(server: TestServer, edit: impl FnOnce(&rusqlite::Connection)) -> TestServer {
    let (status, _stderr, directory) = server.stop_keep_directory();
    assert_eq!(status.and_then(|status| status.code()), Some(0));
    {
        let connection =
            rusqlite::Connection::open(directory.path().join("server.sqlite3")).expect("database");
        edit(&connection);
    }
    let config = directory.path().join("server.toml");
    let restarted = TestServer::start(&config, directory);
    wait_until_ready(restarted.address);
    restarted
}

fn lifecycle(home: &Path, action: &str) -> Value {
    ok(
        home,
        &[
            "channel",
            "preview",
            "--profile",
            "eng",
            "--channel",
            "pilot",
            "--action",
            action,
        ],
    )
}

fn apply(home: &Path, action: &str, preview: &Value) -> Value {
    let ticket = preview["data"]["ticket_id"]
        .as_str()
        .expect("ticket")
        .to_owned();
    let phrase = preview["data"]["phrase"]
        .as_str()
        .expect("phrase")
        .to_owned();
    ok(
        home,
        &[
            "channel",
            action,
            "--profile",
            "eng",
            "--channel",
            "pilot",
            "--ticket",
            &ticket,
            "--confirm",
            &phrase,
        ],
    )
}

fn channel_status(home: &Path) -> Value {
    ok(
        home,
        &[
            "channel",
            "status",
            "--profile",
            "eng",
            "--channel",
            "pilot",
            "--json",
        ],
    )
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
        Self::spawn_with(home, cols, rows, no_color, &[], "xterm-256color")
    }

    fn spawn_with(
        home: &Path,
        cols: u16,
        rows: u16,
        no_color: bool,
        args: &[&str],
        term: &str,
    ) -> Self {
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
        command
            .arg("tui")
            .args(args)
            .env("POSTQUAY_HOME", home)
            .env("TERM", term);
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
    fn live_lifecycle_terminal_requires_typed_phrases() {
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
        let mut server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);

        let state = home();
        let guard = start(&state);
        issuer.set_next_subject("synthetic-subject");
        ok(
            &state,
            &[
                "login",
                "--profile",
                "eng",
                "--origin",
                &origin,
                "--device-code",
                "--yes",
            ],
        );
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
        let channel_id = created["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        let agent_id = created["data"]["agent_id"]
            .as_str()
            .expect("agent id")
            .to_owned();
        ok(&state, &["channel", "start", "pilot", "--profile", "eng"]);

        // Publish one synthetic message directly to the server so the
        // lifecycle screen can be swept for content it must never render.
        let admin = exchange_token(
            &issuer,
            &server,
            "synthetic-subject",
            &Uuid::new_v4().to_string(),
        );
        let (status, session) = support::server::post(
            server.address,
            "/v1/sessions",
            &serde_json::json!({
                "channel_id": channel_id,
                "agent_id": agent_id,
                "tool_label": "postquay",
            }),
            Some(&admin),
        );
        assert_eq!(status, 201, "session failed: {session}");
        let session_id = session["session_id"]
            .as_str()
            .expect("session id")
            .to_owned();
        let (status, published) = support::server::post(
            server.address,
            &format!("/v1/channels/{channel_id}/messages"),
            &serde_json::json!({
                "message_id": Uuid::new_v4().to_string(),
                "operation_id": Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": session_id,
                "kind": "status",
                "subject": SUBJECT_MARKER,
                "body": BODY_MARKER,
            }),
            Some(&admin),
        );
        assert_eq!(status, 201, "publish failed: {published}");

        let mut view = Pty::spawn(&state, 120, 40, true);
        expect(&view, "CHANNELS", "live channel list");
        expect(&view, "pilot", "live remote channel");
        assert_eq!(
            channel_status(&state)["data"]["phase"].as_str(),
            Some("open")
        );

        // Demo keys on the channel list never archive, restore or purge. The
        // lifecycle screen is only reachable through Y.
        view.send(b"ag");
        sleep(Duration::from_millis(500));
        assert_eq!(
            channel_status(&state)["data"]["phase"].as_str(),
            Some("open"),
            "a simulation key changed the lifecycle phase"
        );

        // Y opens the live lifecycle read.
        view.send(b"y");
        expect(&view, "Y · LIFECYCLE", "lifecycle screen");
        expect(&view, "Phase", "lifecycle phase");
        expect(&view, "open", "open phase");
        expect(&view, "Fresh", "fresh lifecycle read");
        let lifecycle_text = view.text();
        assert!(
            !lifecycle_text.contains(BODY_MARKER),
            "the lifecycle read rendered a body:\n{lifecycle_text}"
        );
        assert!(
            !lifecycle_text.contains(SUBJECT_MARKER),
            "the lifecycle read rendered a subject:\n{lifecycle_text}"
        );

        // A shows the archive preview; Enter opens the phrase form and a wrong
        // phrase is refused locally before any server mutation.
        view.send(b"a");
        expect(&view, "Preview", "archive preview");
        expect(&view, "ARCHIVE pilot", "archive phrase");
        view.send(b"\r");
        expect(&view, "CONFIRM · ARCHIVE", "archive confirmation");
        expect(&view, "Type the exact phrase", "archive phrase field");
        view.send(b"wrong\r");
        expect(&view, "exactly to confirm", "wrong archive phrase");
        view.send(b"\x1b");
        expect(&view, "Cancelled", "archive cancellation");
        view.send(b"\x1b");
        expect(&view, "CHANNELS", "back to channels");

        // Archive through the CLI ticket, then move the restore deadline into
        // the past on the stopped server (S7-R11) so the purge preview is
        // available. This is a fixture edit, not a production clock hook.
        let archive = lifecycle(&state, "archive");
        let archived = apply(&state, "archive", &archive);
        assert_eq!(archived["data"]["state"].as_str(), Some("archived"));
        let channel = channel_id.clone();
        server = restart_with(server, move |connection| {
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

        // Re-read the lifecycle until the worker reconnects and reports the
        // archived phase.
        view.send(b"y");
        expect(&view, "Y · LIFECYCLE", "archived lifecycle screen");
        let deadline = Instant::now() + WAIT;
        loop {
            view.send(b"r");
            if view.wait_text("archived", Duration::from_millis(500)) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the archived lifecycle read did not arrive:\n{}",
                view.text()
            );
            sleep(Duration::from_millis(500));
        }
        expect(&view, "Fresh", "fresh archived read");

        // O shows the restore preview and requires the exact phrase.
        view.send(b"o");
        expect(&view, "Preview", "restore preview");
        expect(&view, "RESTORE pilot", "restore phrase");
        view.send(b"\r");
        expect(&view, "CONFIRM · RESTORE", "restore confirmation");
        view.send(b"wrong\r");
        expect(&view, "exactly to confirm", "wrong restore phrase");
        view.send(b"\x1b");
        expect(&view, "Cancelled", "restore cancellation");

        // P shows the purge preview with the earliest time and requires the
        // exact phrase.
        view.send(b"p");
        expect(&view, "Preview", "purge preview");
        expect(&view, "PURGE pilot", "purge phrase");
        expect(&view, "earliest purge", "purge earliest time");
        view.send(b"\r");
        expect(&view, "CONFIRM · PURGE", "purge confirmation");
        view.send(b"wrong\r");
        expect(&view, "exactly to confirm", "wrong purge phrase");
        view.send(b"\x1b");
        expect(&view, "Cancelled", "purge cancellation");
        view.send(b"\x1b");
        expect(&view, "CHANNELS", "back to channels after previews");

        // The same lifecycle screen in an SSH-safe inline session never enters
        // the alternate screen and still requires the exact server phrase.
        let mut inline = Pty::spawn_with(
            &state,
            120,
            40,
            true,
            &["--no-alt-screen"],
            "xterm-256color",
        );
        expect(&inline, "CHANNELS", "inline channel list");
        expect(&inline, "pilot", "inline remote channel");
        inline.send(b"y");
        expect(&inline, "Y · LIFECYCLE", "inline lifecycle screen");
        expect(&inline, "archived", "inline archived phase");
        inline.send(b"o");
        expect(&inline, "RESTORE pilot", "inline restore phrase");
        inline.send(b"\r");
        expect(&inline, "CONFIRM · RESTORE", "inline restore confirmation");
        inline.send(b"wrong\r");
        expect(&inline, "exactly to confirm", "inline wrong phrase");
        inline.send(b"\x1b");
        expect(&inline, "Cancelled", "inline cancellation");
        inline.send(b"\x1b");
        expect(&inline, "CHANNELS", "inline back to channels");
        assert!(
            !inline.raw().contains("\u{1b}[?1049h"),
            "--no-alt-screen entered the alternate screen"
        );
        inline.send(b"q");
        assert!(inline.wait_exit(Duration::from_secs(10)).success());

        // A stale read blocks mutations but not reads: after the 30 s gate,
        // R re-reads and the phase is still archived.
        view.send(b"y");
        expect(&view, "Y · LIFECYCLE", "stale lifecycle screen");
        expect(&view, "archived", "archived phase before stale");
        sleep(Duration::from_secs(31));
        view.send(b"\x1b[B");
        expect(&view, "STALE", "stale lifecycle read");
        view.send(b"o");
        expect(
            &view,
            "Lifecycle is STALE · press R to re-read",
            "stale mutation block",
        );
        view.send(b"r");
        assert!(
            view.wait_text("Fresh", STALE_WAIT),
            "R did not re-read the lifecycle:\n{}",
            view.text()
        );
        expect(&view, "archived", "archived phase after re-read");
        view.send(b"\x1b");
        expect(&view, "CHANNELS", "back to channels after stale");

        // ACK and the seven-day advance do nothing in live mode.
        let before = channel_status(&state);
        view.send(b"ACKg");
        sleep(Duration::from_millis(750));
        let after = channel_status(&state);
        assert_eq!(
            after["data"]["phase"], before["data"]["phase"],
            "a demo key changed the lifecycle phase"
        );
        assert_eq!(
            after["data"]["generation"], before["data"]["generation"],
            "a demo key changed the generation"
        );

        // L remains the persistent local detach; the channel leaves the live
        // list and stays detached after a service restart.
        view.send(b"\x1b");
        expect(&view, "CHANNELS", "back to channels before detach");
        view.send(b"l");
        expect(&view, "L · DETACH", "detach view");
        expect(&view, "Type DETACH", "detach confirmation");
        view.send(b"\r");
        expect(&view, "CONFIRM · DETACH", "detach dialog");
        view.send(b"DETACH\r");
        expect(&view, "Detached pilot locally", "detach result");
        assert!(
            !view.text().contains("› pilot"),
            "the detached channel is still listed:\n{}",
            view.text()
        );
        let after_detach = snapshot(&state);
        assert!(
            after_detach["data"]["channels"]
                .as_array()
                .expect("channels")
                .iter()
                .any(|channel| channel["name"].as_str() == Some("pilot")),
            "local detach removed the channel from the daemon: {after_detach}"
        );

        // No credential, invitation secret, token, body or subject in the
        // lifecycle screen or raw terminal stream.
        let raw = view.raw();
        assert!(!raw.contains("issuer-access-token"), "token leaked");
        assert!(!raw.contains("synthetic-unlock"), "keyring secret leaked");

        view.send(b"q");
        assert!(view.wait_exit(Duration::from_secs(10)).success());
        stop(&state, guard);

        // Restart the service and prove the detach is durable.
        let guard = start(&state);
        let list = ok(&state, &["channel", "list", "--all"]);
        let detached = list["data"]["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .find(|channel| channel["name"].as_str() == Some("pilot"))
            .expect("detached channel listed");
        assert_eq!(detached["observed"].as_str(), Some("detached"));
        assert_eq!(detached["binding_count"].as_u64(), Some(0));
        assert!(detached["detached_at"].as_str().is_some());
        stop(&state, guard);
        let _ = server.stop_gracefully();
    }
}
