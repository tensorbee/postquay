#![cfg(unix)]

//! Live terminal integration tests. They use a real pseudo-terminal and the
//! foreground daemon with disposable synthetic state.

#[path = "support/git.rs"]
mod fixture_git;
#[path = "support/scratch.rs"]
mod scratch;

use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};
use uuid::Uuid;

fn home() -> TempHome {
    TempHome::new()
}

/// Removes the disposable home, journal and spool on success and failure. Tests
/// that call `cleanup` explicitly still get the drop guard as a backstop.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new() -> Self {
        let id = Uuid::new_v4().to_string();
        let path = scratch::dir(format!("pq-tui-{}-{}", std::process::id(), &id[..8]));
        Self { path }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl std::ops::Deref for TempHome {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TempHome {
    fn as_ref(&self) -> &Path {
        &self.path
    }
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

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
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

fn session_run_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    run_stdin(home, cwd, &session_args(binding, args), input)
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
            .stderr(Stdio::inherit())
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

fn raw_request(home: &Path, value: Value) -> Value {
    use std::io::Read as _;
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(home.join("service.sock")).unwrap();
    stream.write_all(value.to_string().as_bytes()).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).unwrap();
    serde_json::from_slice(&buffer).expect("response envelope")
}

fn snapshot(home: &Path) -> Value {
    raw_request(
        home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "snapshot",
        }),
    )
}

fn wait_channel_state(home: &Path, name: &str, desired: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let value = snapshot(home);
        let channel = value["data"]["channels"].as_array().and_then(|channels| {
            channels
                .iter()
                .find(|channel| channel["name"].as_str() == Some(name))
        });
        if channel.and_then(|channel| channel["desired"].as_str()) == Some(desired) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(50));
    }
}

fn wait_paused(home: &Path, paused: bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let value = envelope(&run(home, &["service", "state"]));
        if value["data"]["paused"].as_bool() == Some(paused) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(50));
    }
}

/// Create a channel with two bindings and one question/answer thread.
fn prepare(home: &Path) -> (String, String) {
    let root = home.join("workspace");
    fs::create_dir_all(&root).unwrap();
    assert!(
        run(
            home,
            &["channel", "create", "cleanroom", "--agent", "infra"]
        )
        .status
        .success()
    );
    let infra = bind(home, &root, "cleanroom", "infra");
    let owner = bind(home, &root, "cleanroom", "owner");
    assert!(
        run(home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    let question = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "question",
        "subject": "Confirm the staging window",
        "body": "The dry run passed.",
        "requires_response": true,
    });
    let sent = session_run_stdin(
        home,
        &root,
        &infra,
        &["agent", "send", "--stdin", "--json"],
        question.to_string().as_bytes(),
    );
    assert!(
        sent.status.success(),
        "send failed: {}",
        String::from_utf8_lossy(&sent.stdout)
    );
    let message_id = envelope(&sent)["data"]["message_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let answer = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "parent_id": message_id,
        "kind": "answer",
        "body": "Friday is approved.",
        "requires_response": false,
    });
    let replied = session_run_stdin(
        home,
        &root,
        &owner,
        &["agent", "reply", "--stdin", "--json"],
        answer.to_string().as_bytes(),
    );
    assert!(
        replied.status.success(),
        "reply failed: {}",
        String::from_utf8_lossy(&replied.stdout)
    );
    (infra, owner)
}

struct Pty {
    master: File,
    /// The slave side is kept so a test can prove raw mode was restored after
    /// the child exits.
    slave: File,
    output: Arc<Mutex<Vec<u8>>>,
    child: Child,
    cols: u16,
    rows: u16,
}

/// Minimal terminal emulator for the escape sequences ratatui emits. Tests
/// assert against the visible screen because ratatui only writes changed
/// cells, so words in the raw byte stream can be split across cursor moves.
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
        Self::spawn_command(command, cols, rows)
    }

    fn spawn_command(mut command: Command, cols: u16, rows: u16) -> Self {
        let mut master_fd: libc::c_int = 0;
        let mut slave_fd: libc::c_int = 0;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let termp = std::ptr::null_mut::<libc::termios>();
        let winp = &ws as *const libc::winsize as *mut libc::winsize;
        let result = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                termp,
                winp,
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
                        // An inline viewport asks the terminal for its cursor
                        // position. A real terminal answers; this harness
                        // answers so `--no-alt-screen` and `TERM=dumb` use the
                        // same ratatui code path.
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
            slave,
            output,
            child,
            cols,
            rows,
        }
    }

    /// Whether the slave terminal is still in raw mode. A restored session has
    /// canonical input and echo enabled again.
    fn raw_mode(&self) -> bool {
        let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
        // macOS revokes the slave once the session leader exits. The master
        // reports the same terminal settings there.
        let terminal = if cfg!(target_os = "macos") {
            &self.master
        } else {
            &self.slave
        };
        let result = unsafe { libc::tcgetattr(terminal.as_raw_fd(), termios.as_mut_ptr()) };
        assert_eq!(
            result,
            0,
            "tcgetattr failed: {}",
            std::io::Error::last_os_error()
        );
        let termios = unsafe { termios.assume_init() };
        termios.c_lflag & libc::ICANON == 0
    }

    fn signal(&self, signal: libc::c_int) {
        let result = unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
        assert_eq!(
            result,
            0,
            "kill failed: {}",
            std::io::Error::last_os_error()
        );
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

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to pty");
        self.master.flush().expect("flush pty");
    }

    fn text(&self) -> String {
        let bytes = self.output.lock().expect("pty output").clone();
        render_screen(&bytes, self.cols, self.rows)
    }

    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().expect("pty output")).into_owned()
    }

    fn clear_text(&self) {
        // The visible screen is emulated from the whole stream, so clearing the
        // raw buffer would drop unchanged cells. Tests assert the current
        // screen instead, which is what `text()` returns.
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

    fn wait_gone(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.text().contains(needle) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(25));
        }
    }

    /// Whether the program wrote this. What it wrote last may still be on its
    /// way through the reader when it has ended.
    fn wrote(&self, bytes: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.raw().contains(bytes) {
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(5));
        }
        true
    }

    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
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

#[test]
fn two_live_views_and_detaching_one_keeps_the_service() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    let (_infra, _owner) = prepare(&home);

    let mut first = Pty::spawn(&home, 100, 30, false);
    let mut second = Pty::spawn(&home, 100, 30, false);

    assert!(
        first.wait_text("cleanroom", Duration::from_secs(30)),
        "first view did not show the channel: {:?}",
        first.text()
    );
    assert!(
        second.wait_text("cleanroom", Duration::from_secs(30)),
        "second view did not show the channel: {:?}",
        second.text()
    );
    assert!(first.wait_text("Confirm the staging window", Duration::from_secs(30)));
    assert!(second.wait_text("Confirm the staging window", Duration::from_secs(30)));

    assert!(!first.text().contains("zulu-update"));
    assert!(!second.text().contains("zulu-update"));
    assert!(
        run(
            &home,
            &["channel", "create", "zulu-update", "--agent", "zulu-agent"]
        )
        .status
        .success()
    );
    assert!(
        first.wait_text("zulu-update", Duration::from_secs(6)),
        "first view did not receive the new channel: {:?}",
        first.text()
    );
    assert!(
        second.wait_text("zulu-update", Duration::from_secs(6)),
        "second view did not receive the new channel: {:?}",
        second.text()
    );

    first.send(b"q");
    let status = first.wait_exit(Duration::from_secs(30));
    assert!(status.success(), "first view exited with {status:?}");
    assert!(
        first.wrote("\u{1b}[?1049l"),
        "the terminal was not restored: {:?}",
        first.raw()
    );

    let running = run(&home, &["service", "status"]);
    assert!(
        running.status.success(),
        "service died after detach: {}",
        String::from_utf8_lossy(&running.stdout)
    );
    assert_eq!(
        envelope(&running)["data"]["state"].as_str(),
        Some("running")
    );

    second.send(b"q");
    assert!(second.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "status"]).status.success());

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn stale_reconnect_narrow_resize_and_no_color() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let mut view = Pty::spawn(&home, 100, 30, true);
    assert!(
        view.wait_text("cleanroom", Duration::from_secs(30)),
        "live view did not start: {:?}",
        view.text()
    );
    assert!(
        !view.raw().contains("\u{1b}[38;2") && !view.raw().contains("\u{1b}[48;2"),
        "NO_COLOR emitted truecolor: {:?}",
        view.raw()
    );

    view.resize(40, 12);
    assert!(
        view.wait_text("Resize", Duration::from_secs(3)),
        "narrow layout did not render the resize hint: {:?}",
        view.text()
    );
    // N and B are blocked while the layout is too small; neither opens a form
    // and neither writes a channel or binding.
    view.send(b"nb");
    sleep(Duration::from_millis(250));
    assert_eq!(
        snapshot(&home)["data"]["channel_count"].as_u64(),
        Some(1),
        "a blind mutation ran while the layout was too small"
    );
    assert!(!view.text().contains("NEW CHANNEL"), "{}", view.text());
    assert!(!view.text().contains("BIND WORKSPACE"), "{}", view.text());

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    assert!(
        view.wait_text("STALE", Duration::from_secs(6)),
        "stale state was not shown: {:?}",
        view.text()
    );

    view.resize(100, 30);
    let mut service = start(&home);
    wait_ready(&home);
    assert!(
        run(
            &home,
            &["channel", "create", "after-restart", "--agent", "after"]
        )
        .status
        .success()
    );
    view.send(b"r");
    assert!(
        view.wait_text("after-restart", Duration::from_secs(6)),
        "view did not receive fresh post-restart data: {:?}",
        view.text()
    );
    assert!(
        view.wait_text("Live", Duration::from_secs(6)),
        "live status was not restored: {:?}",
        view.text()
    );

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "status"]).status.success());

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn snapshot_is_read_only_bounded_and_rejects_sessions() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let request = || {
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "snapshot",
        })
    };
    let first = raw_request(&home, request());
    assert_eq!(first["ok"].as_bool(), Some(true));
    let channels = first["data"]["channels"].as_array().unwrap();
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0]["name"].as_str(), Some("cleanroom"));
    assert_eq!(channels[0]["bindings"].as_array().unwrap().len(), 2);
    assert_eq!(channels[0]["threads"].as_array().unwrap().len(), 1);
    assert_eq!(
        channels[0]["threads"][0]["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let second = raw_request(&home, request());
    assert_eq!(first["data"], second["data"], "snapshot mutated state");

    let with_session = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "snapshot",
            "session": "not-a-capability",
        }),
    );
    assert_eq!(
        with_session["error"]["code"].as_str(),
        Some("operator_forbidden")
    );
    assert_eq!(with_session["error"]["retryable"].as_bool(), Some(false));

    let database = open_db(home.join("journal.sqlite"));
    for index in 0..101 {
        database
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, ?2, 'stopped', 'stopped', 0,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![Uuid::new_v4().to_string(), format!("synthetic-{index:03}")],
            )
            .unwrap();
    }
    drop(database);
    let capped = raw_request(&home, request());
    assert_eq!(capped["ok"].as_bool(), Some(true), "{capped}");
    assert_eq!(capped["data"]["channel_count"].as_u64(), Some(102));
    assert_eq!(capped["data"]["channels_truncated"].as_bool(), Some(true));
    assert_eq!(capped["data"]["channels"].as_array().unwrap().len(), 100);

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn snapshot_bounds_large_history_and_keeps_a_quiet_channel() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    assert!(
        run(
            &home,
            &["channel", "create", "loud", "--agent", "loud-agent"]
        )
        .status
        .success()
    );
    assert!(
        run(
            &home,
            &["channel", "create", "quiet", "--agent", "quiet-agent"]
        )
        .status
        .success()
    );

    let database = open_db(home.join("journal.sqlite"));
    let loud_channel: String = database
        .query_row(
            "SELECT channel_id FROM channels WHERE name = 'loud'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let loud_agent: String = database
        .query_row(
            "SELECT agent_id FROM memberships WHERE channel_id = ?1",
            [&loud_channel],
            |row| row.get(0),
        )
        .unwrap();
    let quiet_channel: String = database
        .query_row(
            "SELECT channel_id FROM channels WHERE name = 'quiet'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let quiet_agent: String = database
        .query_row(
            "SELECT agent_id FROM memberships WHERE channel_id = ?1",
            [&quiet_channel],
            |row| row.get(0),
        )
        .unwrap();

    let transaction = database.unchecked_transaction().unwrap();
    for index in 0..608 {
        let message_id = Uuid::new_v4().to_string();
        let body = if index >= 600 {
            "x".repeat(65_536)
        } else {
            format!("small-body-{index:03}")
        };
        transaction
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, ?4, ?5,
                         '2026-01-01T00:00:00Z')",
                rusqlite::params![
                    &loud_channel,
                    &message_id,
                    &loud_agent,
                    format!("loud-subject-{index:03}"),
                    body
                ],
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, 1,
                         '2026-01-01T00:00:00Z', ?5)",
                rusqlite::params![
                    &loud_channel,
                    (index + 1) as i64,
                    Uuid::new_v4().to_string(),
                    &loud_agent,
                    json!({"message_id": message_id}).to_string()
                ],
            )
            .unwrap();
    }
    let quiet_message = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body, created_at)
             VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, 'quiet-subject',
                     'quiet-body', '2026-01-01T00:00:00Z')",
            rusqlite::params![&quiet_channel, &quiet_message, &quiet_agent],
        )
        .unwrap();
    transaction
        .execute(
            "INSERT INTO events
             (channel_id, sequence, event_id, kind, actor_agent_id, generation,
              created_at, payload)
             VALUES (?1, 1, ?2, 'message_published', ?3, 1,
                     '2026-01-01T00:00:00Z', ?4)",
            rusqlite::params![
                &quiet_channel,
                Uuid::new_v4().to_string(),
                &quiet_agent,
                json!({"message_id": quiet_message}).to_string()
            ],
        )
        .unwrap();
    transaction.commit().unwrap();
    drop(database);

    let value = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "snapshot",
        }),
    );
    assert_eq!(value["ok"].as_bool(), Some(true), "{value}");
    assert_eq!(value["data"]["channel_count"].as_u64(), Some(2));
    assert_eq!(value["data"]["channels_truncated"].as_bool(), Some(false));
    let channels = value["data"]["channels"].as_array().unwrap();
    let loud = channels
        .iter()
        .find(|channel| channel["name"].as_str() == Some("loud"))
        .expect("loud channel");
    let quiet = channels
        .iter()
        .find(|channel| channel["name"].as_str() == Some("quiet"))
        .expect("quiet channel");

    assert_eq!(loud["message_count"].as_u64(), Some(608));
    assert_eq!(loud["truncated"].as_bool(), Some(true));
    let included: usize = loud["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|thread| thread["messages"].as_array().unwrap().len())
        .sum();
    assert!(included > 0 && included < 608, "included {included}");
    assert!(
        loud["threads"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|thread| thread["messages"].as_array().unwrap())
            .any(|message| message["body_truncated"].as_bool() == Some(true))
    );

    assert_eq!(quiet["thread_count"].as_u64(), Some(1));
    assert_eq!(quiet["truncated"].as_bool(), Some(false));
    assert_eq!(
        quiet["threads"][0]["messages"][0]["body"].as_str(),
        Some("quiet-body")
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn compact_review_queue_opens_the_selected_revision_and_preserves_it_on_refresh() {
    let home = home();
    let _service = start(&home);
    wait_ready(&home);
    let root = home.join("review-worktree");
    fs::create_dir(&root).expect("worktree");
    let git = |args: &[&str]| {
        let output = fixture_git::fixture(&root)
            .args([
                "-c",
                "user.name=Synthetic",
                "-c",
                "user.email=synthetic@example.invalid",
            ])
            .args(args)
            .output()
            .expect("fixture Git command");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--quiet", "--template="]);
    let commit = |message| {
        git(&["commit", "--quiet", "--allow-empty", "-m", message]);
        git(&["rev-parse", "HEAD"])
    };
    let base = commit("Synthetic base");
    let heads = [commit("First target"), commit("Second target")];
    let reviewer_root = home.join("reviewer-worktree");
    git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        reviewer_root.to_str().unwrap(),
        &heads[1],
    ]);
    assert!(
        run(
            &home,
            &["channel", "create", "reviews", "--agent", "author"]
        )
        .status
        .success()
    );
    let author = bind(&home, &root, "reviews", "author");
    let reviewer = bind(&home, &reviewer_root, "reviews", "reviewer");
    assert!(
        run(&home, &["channel", "start", "reviews"])
            .status
            .success()
    );
    let mut reviews = heads.map(|head| {
        let request = json!({
            "operation_id": Uuid::new_v4().to_string(), "reviewer": "reviewer",
            "target": {"repository": "Synthetic", "base": base, "head": head, "scope": "Check the target"},
        });
        let reply = session_run_stdin(
            &home, &root, &author, &["agent", "review", "request", "--stdin", "--json"],
            request.to_string().as_bytes(),
        );
        assert!(reply.status.success(), "{reply:?}");
        (envelope(&reply)["data"].clone(), head)
    });
    reviews.sort_by(|a, b| a.0["review_id"].as_str().cmp(&b.0["review_id"].as_str()));
    let (selected, head) = &reviews[1];

    let mut command = command(&home, &["tui", "reviews"]);
    command.current_dir(&root).env("TERM", "xterm-256color");
    let mut terminal = Pty::spawn_command(command, 64, 20);
    let timeout = Duration::from_secs(10);
    let opened = format!("Head `{head}`");
    let row = format!("> Review requested · {}", &head[..12]);
    assert!(
        terminal.wait_text(&head[..12], timeout),
        "{}",
        terminal.text()
    );
    terminal.send(b"\x1b[B");
    assert!(terminal.wait_text(&row, timeout), "{}", terminal.text());
    terminal.send(b"\r");
    assert!(terminal.wait_text(&opened, timeout), "{}", terminal.text());
    terminal.send(b"\x1b");
    assert!(terminal.wait_text(&row, timeout), "{}", terminal.text());

    let verdict = json!({
        "operation_id": Uuid::new_v4().to_string(), "review_id": selected["review_id"], "pass": 1,
        "pass_id": selected["pass_id"], "action": {"head": head,
            "result": "changes_requested", "evidence": "Synthetic review result"},
    });
    let reply = session_run_stdin(
        &home,
        &reviewer_root,
        &reviewer,
        &["agent", "review", "verdict", "--stdin", "--json"],
        verdict.to_string().as_bytes(),
    );
    assert!(reply.status.success(), "{reply:?}");
    terminal.send(b"r");
    let updated = format!("> Changes requested · {}", &head[..12]);
    assert!(terminal.wait_text(&updated, timeout), "{}", terminal.text());
    terminal.send(b"q");
    assert!(terminal.wait_exit(timeout).success());
}

#[test]
fn operator_session_cannot_open_the_live_view() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    let (infra, _owner) = prepare(&home);

    let output = run_in(
        &home,
        &home.join("workspace"),
        &[
            "session",
            "launch",
            "--binding",
            &infra,
            "--",
            env!("CARGO_BIN_EXE_postquay"),
            "tui",
        ],
    );
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn keyboard_onboarding_controls_pause_and_restart_recovery() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    let mut view = Pty::spawn(&home, 110, 34, false);
    assert!(
        view.wait_text("Live", Duration::from_secs(30)),
        "live view did not start: {:?}",
        view.text()
    );
    assert!(
        view.wait_text("0 channels", Duration::from_secs(30)),
        "empty channel list was not shown: {:?}",
        view.text()
    );

    view.clear_text();
    view.send(b"ojlhvdcagt");
    sleep(Duration::from_millis(150));
    assert!(!view.text().contains("NEW CHANNEL"), "{}", view.text());
    assert!(!view.text().contains("BIND WORKSPACE"), "{}", view.text());
    assert_eq!(snapshot(&home)["data"]["channel_count"].as_u64(), Some(0));

    view.clear_text();
    view.send(b"n");
    assert!(
        view.wait_text("NEW CHANNEL", Duration::from_secs(3)),
        "create form did not open: {:?}",
        view.text()
    );
    view.send(b"alpha");
    view.send(b"\t");
    view.send(b"infra");
    view.send(b"\r");
    assert!(
        view.wait_text("Created channel alpha", Duration::from_secs(30)),
        "create result was not shown: {:?}",
        view.text()
    );
    assert!(
        view.wait_text("# alpha", Duration::from_secs(30)),
        "created channel was not refreshed: {:?}",
        view.text()
    );

    view.clear_text();
    view.send(b"b");
    assert!(
        view.wait_text("BIND WORKSPACE", Duration::from_secs(3)),
        "bind form did not open: {:?}",
        view.text()
    );
    view.send(workspace.to_str().unwrap().as_bytes());
    view.send(b"\t");
    view.send(b"infra");
    view.send(b"\r");
    assert!(
        view.wait_text("Bound @infra", Duration::from_secs(20)),
        "bind result was not shown: {:?}",
        view.text()
    );
    let value = snapshot(&home);
    assert_eq!(
        value["data"]["channels"][0]["bindings"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    view.clear_text();
    view.send(b"s");
    assert!(
        view.wait_text("alpha is running", Duration::from_secs(30)),
        "start result was not shown: {:?}",
        view.text()
    );

    view.clear_text();
    view.send(b"n");
    assert!(
        view.wait_text("NEW CHANNEL", Duration::from_secs(3)),
        "second create form did not open: {:?}",
        view.text()
    );
    view.send(b"beta");
    view.send(b"\t");
    view.send(b"beta-agent");
    view.send(b"\r");
    assert!(
        view.wait_text("Created channel beta", Duration::from_secs(30)),
        "second create result was not shown: {:?}",
        view.text()
    );
    assert!(
        view.wait_text("# beta", Duration::from_secs(30)),
        "second channel was not refreshed: {:?}",
        view.text()
    );
    let value = snapshot(&home);
    assert_eq!(value["data"]["channel_count"].as_u64(), Some(2));

    view.clear_text();
    view.send(b"s");
    assert!(
        view.wait_text("beta is running", Duration::from_secs(30)),
        "beta start result was not shown: {:?}",
        view.text()
    );
    assert!(wait_channel_state(
        &home,
        "beta",
        "running",
        Duration::from_secs(30)
    ));

    view.clear_text();
    view.send(b"\x1b[A");
    view.send(b"x");
    assert!(
        view.wait_text("alpha is stopped", Duration::from_secs(30)),
        "stop result was not shown: {:?}",
        view.text()
    );
    assert!(wait_channel_state(
        &home,
        "alpha",
        "stopped",
        Duration::from_secs(30)
    ));
    assert!(wait_channel_state(
        &home,
        "beta",
        "running",
        Duration::from_secs(30)
    ));

    view.clear_text();
    view.send(b"p");
    assert!(
        view.wait_text("Service paused", Duration::from_secs(30)),
        "pause result was not shown: {:?}",
        view.text()
    );
    assert!(view.wait_text("PAUSED", Duration::from_secs(3)));
    assert!(wait_paused(&home, true, Duration::from_secs(30)));

    view.clear_text();
    view.send(b"u");
    assert!(
        view.wait_text("Service resumed", Duration::from_secs(30)),
        "resume result was not shown: {:?}",
        view.text()
    );
    assert!(wait_paused(&home, false, Duration::from_secs(30)));

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    let mut service = start(&home);
    wait_ready(&home);

    let value = snapshot(&home);
    assert_eq!(value["data"]["manual_stop"].as_bool(), Some(false));
    let channels = value["data"]["channels"].as_array().unwrap();
    let alpha = channels
        .iter()
        .find(|channel| channel["name"].as_str() == Some("alpha"))
        .expect("alpha channel");
    let beta = channels
        .iter()
        .find(|channel| channel["name"].as_str() == Some("beta"))
        .expect("beta channel");
    assert_eq!(alpha["desired"].as_str(), Some("stopped"));
    assert_eq!(beta["desired"].as_str(), Some("running"));

    let mut view = Pty::spawn(&home, 110, 34, false);
    assert!(
        view.wait_text("alpha", Duration::from_secs(30)),
        "restarted view did not show alpha: {:?}",
        view.text()
    );
    assert!(
        view.wait_text("beta", Duration::from_secs(30)),
        "restarted view did not show beta: {:?}",
        view.text()
    );
    assert!(
        view.wait_text("Live", Duration::from_secs(30)),
        "restarted view did not reconnect: {:?}",
        view.text()
    );
    view.clear_text();
    view.send(b"\x1b[B");
    view.send(b"x");
    assert!(
        view.wait_text("beta is stopped", Duration::from_secs(30)),
        "down did not select beta: {:?}",
        view.text()
    );
    assert_eq!(
        snapshot(&home)["data"]["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|channel| channel["name"].as_str() == Some("alpha"))
            .unwrap()["desired"]
            .as_str(),
        Some("stopped")
    );
    assert!(wait_channel_state(
        &home,
        "beta",
        "stopped",
        Duration::from_secs(30)
    ));

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn operator_form_cancellation_and_failures_show_service_results() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    let mut view = Pty::spawn(&home, 110, 34, false);
    assert!(
        view.wait_text("Live", Duration::from_secs(30)),
        "live view did not start: {:?}",
        view.text()
    );

    view.clear_text();
    view.send(b"n");
    assert!(
        view.wait_text("NEW CHANNEL", Duration::from_secs(3)),
        "create form did not open: {:?}",
        view.text()
    );
    view.send(b"Bad Name");
    view.send(b"\t");
    view.send(b"infra");
    view.send(b"\r");
    assert!(
        view.wait_text("invalid_name", Duration::from_secs(30)),
        "service failure was not shown: {:?}",
        view.text()
    );
    assert_eq!(snapshot(&home)["data"]["channel_count"].as_u64(), Some(0));

    view.clear_text();
    view.send(b"n");
    assert!(
        view.wait_text("NEW CHANNEL", Duration::from_secs(3)),
        "create form did not reopen: {:?}",
        view.text()
    );
    view.send(b"cancel-me");
    view.send(b"\x1b");
    assert!(
        view.wait_text("Cancelled", Duration::from_secs(3)),
        "cancellation was not shown: {:?}",
        view.text()
    );
    assert_eq!(snapshot(&home)["data"]["channel_count"].as_u64(), Some(0));

    assert!(
        run(&home, &["channel", "create", "alpha", "--agent", "infra"])
            .status
            .success()
    );
    view.clear_text();
    view.send(b"r");
    assert!(
        view.wait_text("alpha", Duration::from_secs(30)),
        "refreshed channel was not shown: {:?}",
        view.text()
    );

    view.clear_text();
    view.send(b"b");
    assert!(
        view.wait_text("BIND WORKSPACE", Duration::from_secs(3)),
        "bind form did not open: {:?}",
        view.text()
    );
    view.send(b"/does/not/exist");
    view.send(b"\t");
    view.send(b"infra");
    view.send(b"\r");
    assert!(
        view.wait_text("invalid_path", Duration::from_secs(30)),
        "bind failure was not shown: {:?}",
        view.text()
    );
    let value = snapshot(&home);
    assert_eq!(
        value["data"]["channels"][0]["bindings"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}
#[test]
fn live_v_and_l_keys_follow_the_demo_meanings_and_demo_keys_do_nothing() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let mut view = Pty::spawn(&home, 100, 30, false);
    assert!(
        view.wait_text("cleanroom", Duration::from_secs(30)),
        "live view did not start: {:?}",
        view.text()
    );

    // The demo's acknowledgement and time controls do nothing in live mode.
    let before = snapshot(&home)["data"].clone();
    view.send(b"ACKg");
    sleep(Duration::from_millis(400));
    assert_eq!(
        snapshot(&home)["data"],
        before,
        "a demo key changed live state"
    );

    // Live V on a local channel is refused; it never opens a departure view.
    view.send(b"v");
    assert!(
        view.wait_text(
            "Coordination is available only on remote",
            Duration::from_secs(3)
        ),
        "live V was not refused: {:?}",
        view.text()
    );
    assert!(!view.text().contains("V · DEPARTURE"), "{}", view.text());

    // Live L on a local channel is refused: persistent detach is a remote
    // profile action (F-039/F-043) and never hides a local channel.
    view.send(b"l");
    assert!(
        view.wait_text("Detach is available only on remote", Duration::from_secs(3)),
        "live L was not refused: {:?}",
        view.text()
    );
    assert!(!view.text().contains("L · DETACH"), "{}", view.text());
    assert!(
        view.wait_text("cleanroom", Duration::from_secs(3)),
        "the local channel disappeared: {:?}",
        view.text()
    );
    let after = snapshot(&home);
    assert_eq!(
        after["data"]["channel_count"].as_u64(),
        Some(1),
        "a refused local detach removed the channel"
    );
    assert!(
        after["data"]["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .any(|channel| channel["name"].as_str() == Some("cleanroom")),
        "{after}"
    );

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn operator_coordination_commands_refuse_a_session_and_keep_the_journal_read_only() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let before = snapshot(&home)["data"].clone();
    for command in [
        "coordination",
        "transition_preview",
        "transition",
        "coordination_grant",
    ] {
        let response = raw_request(
            &home,
            json!({
                "version": 1,
                "request_id": Uuid::new_v4().to_string(),
                "command": command,
                "session": "not-a-capability",
                "profile": "eng",
                "channel": "cleanroom",
            }),
        );
        assert_eq!(
            response["error"]["code"].as_str(),
            Some("operator_forbidden"),
            "{command}: {response}"
        );
        assert_eq!(response["error"]["retryable"].as_bool(), Some(false));
    }
    let after = snapshot(&home)["data"].clone();
    assert_eq!(before, after, "a refused coordination command wrote state");

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn history_key_refuses_a_local_channel_without_opening_a_preview() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let mut view = Pty::spawn(&home, 100, 30, false);
    assert!(
        view.wait_text("cleanroom", Duration::from_secs(30)),
        "live view did not start: {:?}",
        view.text()
    );
    view.send(b"z");
    assert!(
        view.wait_text(
            "History is available only on remote profile channels.",
            Duration::from_secs(30)
        ),
        "Z did not refuse a local channel: {:?}",
        view.text()
    );
    // No History screen, ticket or cutoff is rendered for a local-only channel.
    assert!(!view.text().contains("Z · HISTORY"), "{:?}", view.text());
    assert!(!view.text().contains("Cutoff"), "{:?}", view.text());

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

/// Seed one synthetic remote profile, channel, thread and cached attachment
/// directly into the journal. No credential, identity provider or server is
/// contacted; the profile is signed out, so the keychain is not asked either, and every local command works without it.
fn seed_remote_journal(home: &Path) {
    let timestamp = "2020-01-01T00:00:00Z";
    let connection = open_db(home.join("journal.sqlite"));
    connection
        .execute(
            "INSERT INTO profiles
             (profile_id, name, origin, account_id, device_id, credential_ref,
              desired_state, observed_state, created_at, updated_at)
             VALUES ('00000000-0000-4000-8000-0000000000f1', 'ops',
                     'https://comms.example.test', '00000000-0000-4000-8000-0000000000e9',
                     '00000000-0000-4000-8000-0000000000d1', 'postquay/synthetic',
                     'signed_out', 'signed_out', ?1, ?1)",
            rusqlite::params![timestamp],
        )
        .expect("profile");
    connection
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              created_at, updated_at, profile_id, remote_channel_id)
             VALUES ('00000000-0000-4000-8000-0000000000c1', 1, 'pilot', 'running',
                     'offline', ?1, ?1, '00000000-0000-4000-8000-0000000000f1',
                     'remote-channel')",
            rusqlite::params![timestamp],
        )
        .expect("channel");
    connection
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES ('00000000-0000-4000-8000-0000000000a1', 'infra', ?1)",
            rusqlite::params![timestamp],
        )
        .expect("agent");
    connection
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES ('00000000-0000-4000-8000-0000000000c1',
                     '00000000-0000-4000-8000-0000000000a1', 'infra', ?1, 1, 'remote_self')",
            rusqlite::params![timestamp],
        )
        .expect("membership");
    let messages = [
        (
            "00000000-0000-4000-8000-0000000000e1",
            "question",
            None,
            1,
            true,
            "synthetic question",
        ),
        (
            "00000000-0000-4000-8000-0000000000e2",
            "answer",
            Some("00000000-0000-4000-8000-0000000000e1"),
            2,
            false,
            "synthetic answer",
        ),
        (
            "00000000-0000-4000-8000-0000000000e3",
            "resolution",
            Some("00000000-0000-4000-8000-0000000000e1"),
            3,
            false,
            "synthetic resolution",
        ),
    ];
    for (message_id, kind, parent, sequence, requires_response, body) in messages {
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES ('00000000-0000-4000-8000-0000000000c1', ?1, ?2,
                         'message_published', '00000000-0000-4000-8000-0000000000a1', 1,
                         ?3, ?4)",
                rusqlite::params![
                    sequence,
                    Uuid::new_v4().to_string(),
                    timestamp,
                    json!({"message_id": message_id, "thread_id": "00000000-0000-4000-8000-0000000000e1"})
                        .to_string()
                ],
            )
            .expect("event");
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES ('00000000-0000-4000-8000-0000000000c1', ?1,
                         '00000000-0000-4000-8000-0000000000e1', ?2,
                         '00000000-0000-4000-8000-0000000000a1', ?3, ?4, 'subject', ?5, ?6)",
                rusqlite::params![
                    message_id,
                    parent,
                    kind,
                    if requires_response { 1 } else { 0 },
                    body,
                    timestamp
                ],
            )
            .expect("message");
    }
    let cache = home
        .join("cache")
        .join("attachments")
        .join("00000000-0000-4000-8000-0000000000c1")
        .join("00000000-0000-4000-8000-0000000000e1")
        .join("1");
    fs::create_dir_all(cache.parent().expect("cache parent")).expect("cache dir");
    fs::write(&cache, b"cached attachment").expect("cache file");
    connection
        .execute(
            "INSERT INTO message_attachments
             (channel_id, message_id, attachment_index, origin, name, size_bytes,
              sha256, blob_id, cache_path, verification_state, created_at)
             VALUES ('00000000-0000-4000-8000-0000000000c1',
                     '00000000-0000-4000-8000-0000000000e1', 1, 'remote',
                     'evidence.bin', 17, ?1, ?2, ?3, 'verified', ?4)",
            rusqlite::params![
                "a".repeat(64),
                Uuid::new_v4().to_string(),
                cache.to_string_lossy(),
                timestamp
            ],
        )
        .expect("attachment");
}

fn migrate(home: &Path) {
    let mut service = start(home);
    wait_ready(home);
    assert!(run(home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
}

#[test]
fn help_overlay_plain_mode_and_no_color_match() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let mut plain = Pty::spawn_with(
        &home,
        64,
        20,
        false,
        &["--plain", "--no-color"],
        "xterm-256color",
    );
    assert!(
        plain.wait_text("cleanroom", Duration::from_secs(30)),
        "plain view did not start: {:?}",
        plain.text()
    );
    plain.send(b"?");
    assert!(
        plain.wait_text("POSTQUAY HELP", Duration::from_secs(30)),
        "help overlay did not open: {:?}",
        plain.text()
    );
    for needle in [
        "TRANSFER",
        "JOIN",
        "LEAVE",
        "DETACH",
        "ARCHIVE <name> <id8>",
    ] {
        assert!(
            plain.wait_text(needle, Duration::from_secs(30)),
            "help missing {needle:?}:\n{}",
            plain.text()
        );
    }
    let help = plain.text();
    assert!(
        !help.contains("dry run"),
        "the help overlay rendered content:\n{help}"
    );
    plain.send(b"\x1b");
    assert!(
        plain.wait_gone("POSTQUAY HELP", Duration::from_secs(30)),
        "Esc did not close help: {:?}",
        plain.text()
    );
    let raw = plain.raw();
    for glyph in ["┌", "┐", "└", "┘", "│", "─"] {
        assert!(!raw.contains(glyph), "plain mode emitted {glyph:?}");
    }
    assert!(
        !raw.contains("\x1b[38;2;") && !raw.contains("\x1b[48;2;"),
        "plain mode emitted truecolor"
    );
    plain.send(b"q");
    assert!(plain.wait_exit(Duration::from_secs(30)).success());
    assert!(!plain.raw_mode(), "raw mode was not restored");
    assert!(plain.wrote("\u{1b}[?1049l"));
    assert!(plain.wrote("\u{1b}[?25h"));

    let mut flag = Pty::spawn_with(&home, 100, 30, false, &["--no-color"], "xterm-256color");
    assert!(flag.wait_text("cleanroom", Duration::from_secs(30)));
    assert!(
        !flag.raw().contains("\x1b[38;2;") && !flag.raw().contains("\x1b[48;2;"),
        "--no-color emitted truecolor"
    );
    flag.send(b"q");
    assert!(flag.wait_exit(Duration::from_secs(30)).success());
    assert!(!flag.raw_mode());

    let mut env = Pty::spawn(&home, 100, 30, true);
    assert!(env.wait_text("cleanroom", Duration::from_secs(30)));
    assert!(
        !env.raw().contains("\x1b[38;2;") && !env.raw().contains("\x1b[48;2;"),
        "NO_COLOR emitted truecolor"
    );
    env.send(b"q");
    assert!(env.wait_exit(Duration::from_secs(30)).success());
    assert!(!env.raw_mode());

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn ctrl_c_restores_the_terminal_and_keeps_the_service() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let mut view = Pty::spawn(&home, 100, 30, false);
    assert!(
        view.wait_text("cleanroom", Duration::from_secs(30)),
        "live view did not start: {:?}",
        view.text()
    );
    view.send(b"\x03");
    let status = view.wait_exit(Duration::from_secs(30));
    assert!(status.success(), "Ctrl-C exited with {status:?}");
    assert!(!view.raw_mode(), "Ctrl-C left raw mode enabled");
    assert!(view.wrote("\u{1b}[?1049l"), "alternate screen not left");
    assert!(view.wrote("\u{1b}[?25h"), "cursor not shown");

    assert!(
        run(&home, &["service", "status"]).status.success(),
        "the service died after Ctrl-C"
    );
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn sigterm_and_sighup_restore_the_terminal() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let mut term = Pty::spawn(&home, 100, 30, false);
    assert!(term.wait_text("cleanroom", Duration::from_secs(30)));
    term.signal(libc::SIGTERM);
    let status = term.wait_exit(Duration::from_secs(30));
    assert_eq!(status.code(), Some(143), "SIGTERM exited with {status:?}");
    assert!(!term.raw_mode(), "SIGTERM left raw mode enabled");
    assert!(term.wrote("\u{1b}[?1049l"));
    assert!(term.wrote("\u{1b}[?25h"));

    let mut hup = Pty::spawn(&home, 100, 30, false);
    assert!(hup.wait_text("cleanroom", Duration::from_secs(30)));
    hup.signal(libc::SIGHUP);
    let status = hup.wait_exit(Duration::from_secs(30));
    assert_eq!(status.code(), Some(129), "SIGHUP exited with {status:?}");
    assert!(!hup.raw_mode(), "SIGHUP left raw mode enabled");
    assert!(hup.wrote("\u{1b}[?1049l"));

    assert!(run(&home, &["service", "status"]).status.success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn resize_across_the_floor_and_inline_ssh_sessions() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);

    let mut inline = Pty::spawn_with(
        &home,
        100,
        30,
        false,
        &["--no-alt-screen"],
        "xterm-256color",
    );
    assert!(
        inline.wait_text("cleanroom", Duration::from_secs(30)),
        "inline view did not start: {:?}",
        inline.text()
    );
    assert!(
        !inline.raw().contains("\u{1b}[?1049h"),
        "--no-alt-screen entered the alternate screen"
    );

    inline.resize(64, 20);
    assert!(
        inline.wait_text("Tab Pane", Duration::from_secs(3)),
        "64x20 did not show the compact key bar: {:?}",
        inline.text()
    );
    inline.send(b"?");
    assert!(
        inline.wait_text("POSTQUAY HELP", Duration::from_secs(3)),
        "64x20 did not fit the help overlay: {:?}",
        inline.text()
    );
    inline.send(b"\x1b");
    assert!(inline.wait_gone("POSTQUAY HELP", Duration::from_secs(3)));

    inline.resize(40, 12);
    assert!(
        inline.wait_text("Resize to 64x20+", Duration::from_secs(3)),
        "40x12 did not show the resize hint: {:?}",
        inline.text()
    );
    assert!(
        inline.wait_text("Mutations stay blocked below 64x20", Duration::from_secs(3)),
        "40x12 did not state the mutation gate: {:?}",
        inline.text()
    );
    let before = snapshot(&home)["data"]["channel_count"].as_u64();
    inline.send(b"nb");
    sleep(Duration::from_millis(300));
    assert_eq!(
        snapshot(&home)["data"]["channel_count"].as_u64(),
        before,
        "a blind mutation ran below the floor"
    );
    assert!(!inline.text().contains("NEW CHANNEL"), "{}", inline.text());

    inline.resize(100, 30);
    assert!(
        inline.wait_text("Channel", Duration::from_secs(3)),
        "the full key bar did not return: {:?}",
        inline.text()
    );
    inline.send(b"q");
    assert!(inline.wait_exit(Duration::from_secs(30)).success());
    assert!(!inline.raw_mode(), "inline view left raw mode enabled");

    let mut dumb = Pty::spawn_with(&home, 100, 30, true, &[], "dumb");
    assert!(dumb.wait_text("cleanroom", Duration::from_secs(30)));
    assert!(
        !dumb.raw().contains("\u{1b}[?1049h"),
        "TERM=dumb entered the alternate screen"
    );
    assert!(
        !dumb.raw().contains("\u{1b}[6n"),
        "TERM=dumb asked for a cursor position it cannot answer"
    );
    dumb.send(b"q");
    assert!(dumb.wait_exit(Duration::from_secs(30)).success());
    assert!(!dumb.raw_mode());

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn unicode_and_ascii_widths_keep_the_action_bar_in_place() {
    let home = home();
    migrate(&home);
    seed_remote_journal(&home);
    {
        let database = open_db(home.join("journal.sqlite"));
        database
            .execute(
                "UPDATE channels SET name = '東京e\u{301}' WHERE name = 'pilot'",
                [],
            )
            .unwrap();
    }
    let mut service = start(&home);
    wait_ready(&home);

    let mut view = Pty::spawn(&home, 100, 30, true);
    assert!(
        view.wait_text("東", Duration::from_secs(30)),
        "the wide channel name was not rendered: {:?}",
        view.text()
    );
    let screen = view.text();
    assert!(
        screen.contains("京"),
        "the wide channel name was not rendered: {screen}"
    );
    // Where the name puts what follows it is checked in src/tui.rs.
    assert!(screen.contains("Q Detach"), "no action bar:\n{screen}");

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());
    assert!(!view.raw_mode());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn bind_form_stays_pinned_to_the_channel_id_across_a_rename() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    prepare(&home);
    let before_bindings = snapshot(&home)["data"]["channels"][0]["binding_count"]
        .as_u64()
        .expect("binding count");

    let mut view = Pty::spawn(&home, 100, 30, false);
    assert!(view.wait_text("cleanroom", Duration::from_secs(30)));
    view.send(b"b");
    assert!(
        view.wait_text("BIND WORKSPACE", Duration::from_secs(3)),
        "the bind form did not open: {:?}",
        view.text()
    );
    view.send(home.join("workspace").to_str().unwrap().as_bytes());
    view.send(b"\t");
    view.send(b"infra");

    {
        let database = open_db(home.join("journal.sqlite"));
        database
            .execute(
                "UPDATE channels SET name = 'renamed' WHERE name = 'cleanroom'",
                [],
            )
            .unwrap();
    }
    assert!(
        view.wait_text("renamed", Duration::from_secs(30)),
        "the renamed channel did not appear: {:?}",
        view.text()
    );
    view.send(b"\r");
    assert!(
        view.wait_text("Channel identity changed", Duration::from_secs(30)),
        "the pinned bind form did not refuse the rename: {:?}",
        view.text()
    );
    assert_eq!(
        snapshot(&home)["data"]["channels"][0]["binding_count"].as_u64(),
        Some(before_bindings),
        "a refused pinned form wrote a binding"
    );

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn history_f_previews_and_applies_a_local_trim_without_rendering_content() {
    let home = home();
    migrate(&home);
    seed_remote_journal(&home);
    let mut service = start(&home);
    wait_ready(&home);

    let mut tui = Pty::spawn(&home, 120, 40, false);
    assert!(
        tui.wait_text("pilot", Duration::from_secs(30)),
        "the remote channel was not shown: {:?}",
        tui.text()
    );
    tui.send(b"z");
    assert!(
        tui.wait_text("Z · HISTORY", Duration::from_secs(30)),
        "the History screen did not open: {:?}",
        tui.text()
    );
    // No body, subject, attachment name or path is rendered. After the trim
    // there are none left to render.
    let without_content = |screen: &str| {
        for content in [
            "synthetic question",
            "synthetic answer",
            "evidence.bin",
            "/cache/",
        ] {
            assert!(!screen.contains(content), "{screen}");
        }
    };
    assert!(
        tui.wait_text("local retention policy read.", Duration::from_secs(30)),
        "the preview and policy read did not settle: {:?}",
        tui.text()
    );
    let settled = tui.text();
    assert!(
        settled.contains("Cutoff") && settled.contains("Candidates"),
        "expected persistent History preview fields: {settled}"
    );
    without_content(&settled);
    tui.send(b"f");
    assert!(
        tui.wait_text("Applied", Duration::from_secs(10)),
        "the local trim was not applied: {:?}",
        tui.text()
    );
    let screen = tui.text();
    assert!(screen.contains("1 threads"), "{screen}");
    assert!(screen.contains("3 messages"), "{screen}");
    assert!(screen.contains("Cache"), "{screen}");
    assert!(screen.contains("F previews local"), "{screen}");
    without_content(&screen);

    tui.send(b"q");
    assert!(tui.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[test]
fn settings_updates_opens_with_comma_and_never_contacts_a_host_unasked() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    let mut view = Pty::spawn(&home, 110, 34, false);
    assert!(
        view.wait_text("Live", Duration::from_secs(30)),
        "live view did not start: {:?}",
        view.text()
    );

    view.send(b",");
    assert!(
        view.wait_text("SETTINGS · UPDATES", Duration::from_secs(30)),
        "Settings -> Updates did not open: {:?}",
        view.text()
    );
    assert!(
        view.wait_text("Unmanaged source build", Duration::from_secs(30)),
        "an unmanaged build was not reported: {:?}",
        view.text()
    );
    assert!(
        view.text()
            .contains("No release host is contacted unless you press U."),
        "the operator-only rule was not shown: {:?}",
        view.text()
    );

    // U on an unmanaged source build fails before any host is contacted; the
    // view reports the install requirement and opens no confirmation form.
    view.send(b"u");
    assert!(
        view.wait_text("not a managed install", Duration::from_secs(30)),
        "the unmanaged refusal was not shown: {:?}",
        view.text()
    );
    assert!(
        !view.text().contains("CONFIRM · UPDATE"),
        "an unmanaged check opened a confirmation: {:?}",
        view.text()
    );

    view.send(b"\x1b");
    assert!(
        view.wait_gone("SETTINGS · UPDATES", Duration::from_secs(30)),
        "Esc did not close Settings: {:?}",
        view.text()
    );
    assert!(
        view.wait_text("Live", Duration::from_secs(30)),
        "the live view did not return: {:?}",
        view.text()
    );

    view.send(b"?");
    assert!(
        view.wait_text("POSTQUAY HELP", Duration::from_secs(30)),
        "help overlay did not open: {:?}",
        view.text()
    );
    let help = view.text();
    for needle in ["Settings", "UPDATE", "ROLLBACK"] {
        assert!(help.contains(needle), "help missing {needle:?}:\n{help}");
    }
    view.send(b"\x1b");
    assert!(view.wait_gone("POSTQUAY HELP", Duration::from_secs(30)));

    view.send(b"q");
    assert!(view.wait_exit(Duration::from_secs(30)).success());
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

#[allow(dead_code)]
fn open_db(path: impl AsRef<std::path::Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}
