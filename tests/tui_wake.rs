#![cfg(unix)]

//! F-051 terminal wake activity controls on a real pseudo-terminal. The
//! journal is synthetic and disposable; no credential, identity provider,
//! launcher or server is contacted.

#[path = "support/scratch.rs"]
mod scratch;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};
use uuid::Uuid;

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let id = Uuid::new_v4().to_string();
        let path = scratch::dir(format!("pq-tui-wake-{}-{}", std::process::id(), &id[..8]));
        fs::create_dir_all(&path).expect("state dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
        }
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl std::ops::Deref for TempHome {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        .output()
        .expect("run postquay")
}

/// A disposable service child. Dropping it stops the service, then kills and
/// waits on the process so a failed assertion never leaves a daemon behind.
struct ServiceGuard {
    child: Child,
    home: PathBuf,
}

impl ServiceGuard {
    fn new(child: Child, home: &Path) -> Self {
        Self {
            child,
            home: home.to_path_buf(),
        }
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
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        let _ = run(&self.home, &["service", "stop"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => sleep(Duration::from_millis(25)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

fn start(home: &Path) -> ServiceGuard {
    ServiceGuard::new(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "start"])
            .env("POSTQUAY_HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service"),
        home,
    )
}

fn wait_ready(home: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run(home, &["service", "status"]);
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null);
        if value["data"]["state"].as_str() == Some("running") {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready");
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

struct Pty {
    master: File,
    output: Arc<Mutex<Vec<u8>>>,
    child: Child,
    cols: u16,
    rows: u16,
}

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
        let bytes = self.output.lock().expect("pty output").clone();
        render_screen(&bytes, self.cols, self.rows)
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

fn seed_local_journal(home: &Path) {
    let timestamp = "2026-01-01T00:00:00Z";
    let channel = "00000000-0000-4000-8000-0000000000c1";
    let agent = "00000000-0000-4000-8000-0000000000a1";
    let binding = "00000000-0000-4000-8000-0000000000b1";
    let connection = open_db(home.join("journal.sqlite"));
    connection
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, created_at, updated_at)
             VALUES (?1, 1, 'cleanroom', 'running', 'running', 0, ?2, ?2)",
            rusqlite::params![channel, timestamp],
        )
        .expect("channel");
    connection
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, 'infra', ?2)",
            rusqlite::params![agent, timestamp],
        )
        .expect("agent");
    connection
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES (?1, ?2, 'infra', ?3, 1, 'local')",
            rusqlite::params![channel, agent, timestamp],
        )
        .expect("membership");
    connection
        .execute(
            "INSERT INTO bindings
             (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
             VALUES (?1, ?2, ?3, '/synthetic/workspace', 1, ?4)",
            rusqlite::params![binding, channel, agent, timestamp],
        )
        .expect("binding");
    connection
        .execute(
            "INSERT INTO wake_settings
             (binding_id, channel_id, agent_id, enabled, host, launcher_program,
              launcher_args_json, coalesce_seconds, rate_limit_per_hour,
              max_runtime_seconds, verified_at, last_wake_at, updated_at)
             VALUES (?1, ?2, ?3, 1, 'codex', '/synthetic/launcher', '[]', 60, 6,
                     300, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            rusqlite::params![binding, channel, agent],
        )
        .expect("wake settings");
    connection
        .execute(
            "INSERT INTO wake_records
             (channel_id, message_id, agent_id, binding_id, received_at, notified_at,
              wake_requested_at, session_started_at, claimed_at, handled_at,
              wake_outcome, coalesced, updated_at)
             VALUES (?1, ?2, ?3, ?4,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     NULL,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     'launched', 0,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            rusqlite::params![
                channel,
                "00000000-0000-4000-8000-0000000000e1",
                agent,
                binding
            ],
        )
        .expect("launched record");
    connection
        .execute(
            "INSERT INTO wake_records
             (channel_id, message_id, agent_id, binding_id, received_at, notified_at,
              wake_requested_at, session_started_at, claimed_at, handled_at,
              wake_outcome, failure_class, coalesced, updated_at)
             VALUES (?1, ?2, ?3, ?4,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     NULL, NULL, NULL,
                     'rate_limited', 'rate_limited', 1,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            rusqlite::params![
                channel,
                "00000000-0000-4000-8000-0000000000e2",
                agent,
                binding
            ],
        )
        .expect("rate-limited record");
}

#[test]
fn w_shows_counts_and_failures_and_d_disables_with_a_typed_confirmation() {
    let home = TempHome::new();
    let mut service = start(home.path());
    wait_ready(&home);
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
    drop(service);
    seed_local_journal(&home);
    let mut service = start(home.path());
    wait_ready(&home);

    let mut tui = Pty::spawn(&home, 120, 40, false);
    assert!(
        tui.wait_text("cleanroom", Duration::from_secs(30)),
        "the local channel was not shown: {:?}",
        tui.text()
    );
    tui.send(b"w");
    assert!(
        tui.wait_text("W · WAKE", Duration::from_secs(30)),
        "the wake view did not open: {:?}",
        tui.text()
    );
    assert!(
        tui.wait_text(
            "received 2 · notified 2 · wake 2 · session 1 · claimed 0 · handled 1",
            Duration::from_secs(30)
        ),
        "the stage counts were not rendered: {:?}",
        tui.text()
    );
    assert!(
        tui.wait_text("rate_limited", Duration::from_secs(30)),
        "the failure class was not rendered: {:?}",
        tui.text()
    );
    assert!(
        tui.wait_text(" · verified", Duration::from_secs(30)),
        "the verified state was not rendered: {:?}",
        tui.text()
    );
    assert!(
        !tui.text().contains("/synthetic/launcher"),
        "the launcher path is never rendered: {:?}",
        tui.text()
    );

    tui.send(b"d");
    assert!(
        tui.wait_text("CONFIRM · DISABLE", Duration::from_secs(30)),
        "the confirmation did not open: {:?}",
        tui.text()
    );
    assert!(
        tui.wait_text("Type DISABLE", Duration::from_secs(30)),
        "the typed phrase was not requested: {:?}",
        tui.text()
    );
    tui.send(b"DISABL");
    tui.send(b"E\r");
    assert!(
        tui.wait_text("Host wake disabled", Duration::from_secs(30)),
        "the disable notice did not appear: {:?}",
        tui.text()
    );
    tui.send(b"r");
    assert!(
        tui.wait_text(" · disabled", Duration::from_secs(30)),
        "the refreshed block did not show the binding disabled: {:?}",
        tui.text()
    );

    tui.send(b"\x1b");
    assert!(
        tui.wait_text("Closed", Duration::from_secs(30)),
        "Esc did not return to the channel list: {:?}",
        tui.text()
    );
    tui.send(b"q");
    let status = tui.wait_exit(Duration::from_secs(30));
    assert!(status.success());

    // NO_COLOR renders the same content without colour.
    let mut tui = Pty::spawn(&home, 120, 40, true);
    assert!(
        tui.wait_text("cleanroom", Duration::from_secs(30)),
        "the NO_COLOR channel list was not shown: {:?}",
        tui.text()
    );
    tui.send(b"w");
    assert!(
        tui.wait_text("W · WAKE", Duration::from_secs(30)),
        "the NO_COLOR wake view did not open: {:?}",
        tui.text()
    );
    let raw = String::from_utf8_lossy(&tui.output.lock().expect("pty output")).into_owned();
    for colour in ["38;2;", "48;2;", "38;5;", "48;5;"] {
        assert!(!raw.contains(colour), "NO_COLOR still sent {colour}");
    }
    tui.send(b"q");
    assert!(tui.wait_exit(Duration::from_secs(30)).success());

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut service);
}

#[allow(dead_code)]
fn open_db(path: impl AsRef<std::path::Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}
