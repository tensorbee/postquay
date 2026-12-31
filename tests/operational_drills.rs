//! F-059 operational drill: 25 remote channels across two profiles in one
//! disposable Secret Service, two concurrent 150 MiB transfers, a channel
//! stopped mid-upload, a login expiry fixture, control-latency measurements, a
//! disk-limit record and a measured backup recovery.
//!
//! The drill runs the real `postquay` and `postquay serve` binaries against a
//! loopback server and disposable homes. Every message, channel,
//! profile and attachment is synthetic; no real provider, keyring, host, share
//! or network is contacted. The drill is Linux-only; native macOS and Windows
//! evidence is deferred to F-065. It re-execs itself inside `dbus-run-session`
//! with a temporary `gnome-keyring-daemon` (S11-R6); when that service cannot
//! start it prints `SKIPPED` and records the drill pending, never passed.

#![cfg(target_os = "linux")]

mod support;

use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};
use support::server::{TestServer, invite, invite_link, post, private_tempdir, wait_until_ready};
use uuid::Uuid;

const ENV_MARKER: &str = "POSTQUAY_DRILL_DISPOSABLE_SECRET_SERVICE";
const TEST_NAME: &str = "twenty_five_channels_two_profiles";
const ORG: &str = "88888888-8888-4888-8888-888888888888";
const BOOTSTRAP_SUBJECT: &str = "synthetic-subject";
const ALPHA: &str = "alpha";
const BETA: &str = "beta";
const AGENT: &str = "infra";
const OTHER_AGENT: &str = "builder";
const ALPHA_CHANNELS: usize = 13;
const BETA_CHANNELS: usize = 12;
const LARGE_TRANSFER_BYTES: u64 = 150 * 1024 * 1024;
const TARGET_MS: u64 = 250;
const BACKUP_TARGET_MS: u64 = 60_000;
const MIB: usize = 1024 * 1024;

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
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
}

#[test]
fn twenty_five_channels_two_profiles() {
    if std::env::var_os(ENV_MARKER).is_none() {
        if !tools_available() {
            // S11-R6: a skip is recorded pending, never passed. The tools are
            // present on this machine, so this path is not taken here.
            crate::support::skip::no_secret_service();
            eprintln!("the drill is recorded pending, never passed");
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
            "the disposable Secret Service operational drill failed"
        );
        return;
    }
    run_drill();
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.env("POSTQUAY_HOME", home).env("BROWSER", "true");
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home).args(args).output().expect("run postquay")
}

fn run_stdin(home: &Path, cwd: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = command(home)
        .current_dir(cwd)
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
    child.wait_with_output().expect("wait for postquay")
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

/// One deferred upload whose launching session must stay alive while the
/// daemon transfers the bytes. A real agent host is long-lived; this wrapper
/// runs the send and then sleeps, so the approved session is not revoked when
/// the send command returns. The whole process group is killed on drop.
struct UploadLauncher {
    child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
}

impl UploadLauncher {
    fn spawn(home: &Path, cwd: &Path, binding: &str, args: &[&str], input: &[u8]) -> Self {
        // `$0` and `$@` carry the binary and its arguments, so a checkout or
        // target path containing spaces cannot break the test launcher.
        let script = "\"$0\" \"$@\"; sleep 300";
        let mut launcher = vec![
            "session".to_owned(),
            "launch".to_owned(),
            "--binding".to_owned(),
            binding.to_owned(),
            "--".to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            env!("CARGO_BIN_EXE_postquay").to_owned(),
        ];
        launcher.extend(args.iter().map(|arg| (*arg).to_owned()));
        let mut command = command(home);
        command
            .args(&launcher)
            .current_dir(cwd)
            // Like the wake supervisor, this fixture owns hard cleanup of
            // the entire group, including the sleeping agent.
            .env("POSTQUAY_WAKE_PROCESS_GROUP", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command.process_group(0);
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut launcher = Self {
            child: command.spawn().expect("spawn upload launcher"),
            output: Arc::clone(&output),
            reader: None,
        };
        if let Err(error) = launcher
            .child
            .stdin
            .take()
            .expect("launcher stdin")
            .write_all(input)
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            panic!("write launcher stdin: {error}");
        }
        let mut stdout = launcher.child.stdout.take().expect("launcher stdout");
        let buffer = Arc::clone(&output);
        let reader = thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => buffer
                        .lock()
                        .expect("launcher output")
                        .extend_from_slice(&chunk[..count]),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        launcher.reader = Some(reader);
        launcher
    }

    fn wait_json(&mut self, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let text = String::from_utf8(self.output.lock().expect("launcher output").clone())
                .unwrap_or_default();
            if let Ok(value) = serde_json::from_str(text.trim()) {
                return value;
            }
            if Instant::now() >= deadline {
                panic!("the upload launcher did not print its envelope: {text:?}");
            }
            sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for UploadLauncher {
    fn drop(&mut self) {
        // Because `self.child` is never reaped prior to `Drop`, its PGID is
        // still pinned; unconditionally signal the process group before
        // `wait()` so a surviving `sleep 300` descendant cannot hang
        // `reader.join()` after `session launch` exits (TESTA42-001).
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

struct ServiceGuard {
    child: Child,
    home: PathBuf,
}

impl ServiceGuard {
    fn start(home: &Path) -> Self {
        let child = command(home)
            .args(["service", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service");
        let guard = Self {
            child,
            home: home.to_path_buf(),
        };
        guard.wait_ready();
        guard
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let output = run(&self.home, &["service", "status"]);
            if envelope(&output)["data"]["state"].as_str() == Some("running") {
                return;
            }
            if Instant::now() >= deadline {
                panic!("service did not become ready");
            }
            sleep(Duration::from_millis(25));
        }
    }

    fn stop(mut self) {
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

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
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
}

fn login(home: &Path, profile: &str, origin: &str) -> Value {
    let output = run(
        home,
        &[
            "connect",
            &invite_link(origin, "synthetic-subject"),
            "--profile",
            profile,
            "--yes",
            "--json",
        ],
    );
    let value = envelope(&output);
    assert!(
        output.status.success(),
        "{profile} login failed: {value} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    value
}

fn channel_row<'a>(value: &'a Value, name: &str, profile: &str) -> &'a Value {
    value["data"]["channels"]
        .as_array()
        .expect("channels")
        .iter()
        .find(|channel| {
            channel["name"].as_str() == Some(name) && channel["profile"].as_str() == Some(profile)
        })
        .unwrap_or_else(|| panic!("channel {name:?} under {profile:?} missing: {value}"))
}

fn profile_row<'a>(value: &'a Value, name: &str) -> &'a Value {
    value["data"]["profiles"]
        .as_array()
        .expect("profiles")
        .iter()
        .find(|profile| profile["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("profile {name:?} missing: {value}"))
}

fn bind(home: &Path, workspace: &Path, channel: &str, profile: &str) -> String {
    let value = ok(
        home,
        &[
            "bind",
            workspace.to_str().expect("workspace"),
            "--channel",
            channel,
            "--profile",
            profile,
            "--agent",
            AGENT,
            "--json",
        ],
    );
    value["data"]["binding"]
        .as_str()
        .expect("binding id")
        .to_owned()
}

fn session_run_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    let mut all = vec![
        "session",
        "launch",
        "--binding",
        binding,
        "--",
        env!("CARGO_BIN_EXE_postquay"),
    ];
    all.extend_from_slice(args);
    run_stdin(home, cwd, &all, input)
}

fn send_payload(operation_id: &str, to: &str) -> Vec<u8> {
    format!(
        r#"{{"operation_id":"{operation_id}","to":"{to}","kind":"question","subject":"drill","body":"synthetic drill body"}}"#
    )
    .into_bytes()
}

fn write_large_file(path: &Path, size: u64) {
    let mut file = File::create(path).expect("create large file");
    let block = vec![0x5au8; MIB];
    let mut written = 0u64;
    while written < size {
        let chunk = (size - written).min(block.len() as u64) as usize;
        file.write_all(&block[..chunk]).expect("write large file");
        written += chunk as u64;
    }
    file.flush().expect("flush large file");
}

fn write_sparse_file(path: &Path, size: u64) {
    let file = File::create(path).expect("create sparse file");
    file.set_len(size).expect("set length");
}

fn server_message_count(database: &Path, channel_id: &str) -> i64 {
    let connection =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open server database read-only");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    connection
        .query_row(
            "SELECT count(*) FROM messages WHERE channel_id = ?1",
            [channel_id],
            |row| row.get(0),
        )
        .expect("message count")
}

fn local_upload_state(home: &Path, channel_id: &str) -> String {
    let connection = rusqlite::Connection::open_with_flags(
        home.join("journal.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open local journal read-only");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    let outbox: Vec<(String, String)> = connection
        .prepare("SELECT channel_id, state FROM outbox")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let progress: Vec<(String, i64, i64)> = connection
        .prepare("SELECT state, offset, size_bytes FROM upload_progress WHERE channel_id = ?1")
        .and_then(|mut statement| {
            statement
                .query_map([channel_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let channel: Option<(String, String)> = connection
        .query_row(
            "SELECT desired_state, observed_state FROM channels WHERE channel_id = ?1",
            [channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let held: Vec<(String, String, String)> = connection
        .prepare("SELECT channel_id, operation_id, reason FROM held_drafts")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let profiles: Vec<(String, String, Option<String>)> = connection
        .prepare("SELECT desired_state, observed_state, last_error FROM profiles")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    format!(
        "channel_id={channel_id} channel={channel:?} profiles={profiles:?} outbox={outbox:?} progress={progress:?} held={held:?}"
    )
}

fn server_upload_state(database: &Path, channel_id: &str) -> String {
    let connection =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open server database read-only");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    let rows: Vec<(String, i64, i64)> = connection
        .prepare("SELECT state, durable_offset, size_bytes FROM uploads WHERE channel_id = ?1")
        .and_then(|mut statement| {
            statement
                .query_map([channel_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    format!("uploads={rows:?}")
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(50));
    }
}

/// A live terminal probe: the real TUI under a pseudo-terminal. It measures the
/// first rendered channel pane and is killed on drop.
struct TuiProbe {
    master: File,
    output: Arc<Mutex<Vec<u8>>>,
    child: Child,
}

impl TuiProbe {
    fn spawn(home: &Path) -> Self {
        let mut master_fd: libc::c_int = 0;
        let mut slave_fd: libc::c_int = 0;
        let ws = libc::winsize {
            ws_row: 30,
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
            .args(["tui", "--plain"])
            .env("POSTQUAY_HOME", home)
            .env("TERM", "xterm-256color")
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
        let child = command.spawn().expect("spawn tui");
        drop(slave);
        let output = Arc::new(Mutex::new(Vec::new()));
        let reader = Arc::clone(&output);
        let mut reader_fd = master.try_clone().expect("pty reader");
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
        }
    }

    fn wait_for(&self, needle: &[u8], timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let text = self.output.lock().expect("pty output").clone();
            if text.windows(needle.len()).any(|window| window == needle) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for TuiProbe {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = self.master.flush();
    }
}

fn measure_tui_snapshot(home: &Path) -> u64 {
    let started = Instant::now();
    let probe = TuiProbe::spawn(home);
    let rendered = probe.wait_for(b"CHANNELS", Duration::from_secs(15));
    let elapsed = started.elapsed().as_millis() as u64;
    assert!(rendered, "the live view did not render its channel pane");
    elapsed
}

fn timed(home: &Path, args: &[&str]) -> (u64, Value) {
    let started = Instant::now();
    let output = run(home, args);
    let elapsed = started.elapsed().as_millis() as u64;
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    (elapsed, envelope(&output))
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

fn run_drill() {
    start_keyring();

    let server_dir = private_tempdir();
    let data_dir = server_dir.path().join("server-data");
    let config = server_dir.path().join("server.toml");
    // Bind on an ephemeral loopback port, then record the bound origin in
    // server_settings so invitations carry the exact origin without a port race.
    let text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n\
         [auth]\n\
         access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
         [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
         admin = \"{BOOTSTRAP_SUBJECT}\"\n",
        data_dir.display(),
    );
    fs::write(&config, text).expect("write server config");
    let server = TestServer::start(&config, server_dir);
    wait_until_ready(server.address);
    let origin = format!("http://{}", server.address);
    // Pin the bound address and public_origin in server.toml so restarts keep
    // the exact port without any initial bind-and-drop race.
    let pinned = fs::read_to_string(&config)
        .expect("read server.toml")
        .replace(
            "listen = \"127.0.0.1:0\"",
            &format!("listen = \"{}\"", server.address),
        );
    fs::write(&config, format!("public_origin = \"{origin}\"\n{pinned}")).expect("pin server.toml");
    let database = data_dir.join("server.sqlite3");
    {
        let db = rusqlite::Connection::open(&database).expect("server db");
        db.busy_timeout(Duration::from_secs(5))
            .expect("busy timeout");
        db.execute(
            "INSERT OR REPLACE INTO server_settings (name, value, updated_at)
             VALUES ('public_origin', ?1, '2026-01-01T00:00:00Z')",
            rusqlite::params![&origin],
        )
        .expect("public_origin");
    }

    let home = private_tempdir();
    let daemon = ServiceGuard::start(home.path());

    let alpha_login = login(home.path(), ALPHA, &origin);
    let beta_login = login(home.path(), BETA, &origin);
    let alpha_account = alpha_login["data"]["account"]["account_id"]
        .as_str()
        .expect("alpha account")
        .to_owned();
    let beta_account = beta_login["data"]["account"]["account_id"]
        .as_str()
        .expect("beta account")
        .to_owned();
    assert_eq!(alpha_account, beta_account);
    let alpha_device = alpha_login["data"]["device"]["device_id"]
        .as_str()
        .expect("alpha device")
        .to_owned();

    // 25 synthetic remote channels: 13 under alpha and 12 under beta.
    let mut alpha_ids = Vec::new();
    let mut beta_ids = Vec::new();
    for index in 1..=ALPHA_CHANNELS {
        let name = format!("alpha-{index:02}");
        let created = ok(
            home.path(),
            &[
                "channel",
                "create",
                &name,
                "--profile",
                ALPHA,
                "--agent",
                AGENT,
                "--json",
            ],
        );
        alpha_ids.push(
            created["data"]["remote_channel_id"]
                .as_str()
                .expect("alpha remote channel")
                .to_owned(),
        );
        ok(
            home.path(),
            &["channel", "start", &name, "--profile", ALPHA, "--json"],
        );
    }
    for index in 1..=BETA_CHANNELS {
        let name = format!("beta-{index:02}");
        let created = ok(
            home.path(),
            &[
                "channel",
                "create",
                &name,
                "--profile",
                BETA,
                "--agent",
                AGENT,
                "--json",
            ],
        );
        beta_ids.push(
            created["data"]["remote_channel_id"]
                .as_str()
                .expect("beta remote channel")
                .to_owned(),
        );
        ok(
            home.path(),
            &["channel", "start", &name, "--profile", BETA, "--json"],
        );
    }
    assert_eq!(alpha_ids.len(), ALPHA_CHANNELS);
    assert_eq!(beta_ids.len(), BETA_CHANNELS);

    // The three transfer channels need a second active member so the sender can
    // address one. The other profile joins the same account as `builder`; this
    // is one remote channel with two members, not a new channel.
    let admin_token = {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, BOOTSTRAP_SUBJECT, ORG),
                "device": {"hostname_label": "drill-admin", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "admin exchange failed: {body}");
        body["access_token"]
            .as_str()
            .expect("admin token")
            .to_owned()
    };
    let invite_and_join = |remote_id: &str, joiner: &str, name: &str| {
        let (status, invitation) = post(
            server.address,
            &format!("/v1/channels/{remote_id}/invitations"),
            &json!({"intended_account_id": beta_account, "agent_name": OTHER_AGENT}),
            Some(&admin_token),
        );
        assert_eq!(status, 201, "invitation failed: {invitation}");
        let invite = invitation["invite"].as_str().expect("invite");
        let joined = run_stdin(
            home.path(),
            home.path(),
            &[
                "channel",
                "join",
                "--profile",
                joiner,
                "--stdin",
                "--yes",
                "--json",
            ],
            format!("{invite}\n").as_bytes(),
        );
        let value = envelope(&joined);
        assert!(
            joined.status.success(),
            "join failed for {name}: {value} stderr={}",
            String::from_utf8_lossy(&joined.stderr)
        );
        assert_eq!(value["data"]["remote_channel_id"].as_str(), Some(remote_id));
    };
    invite_and_join(&alpha_ids[0], BETA, "alpha-01");
    invite_and_join(&beta_ids[0], ALPHA, "beta-01");
    invite_and_join(&beta_ids[1], ALPHA, "beta-02");

    // Wait until every owner channel reports running.
    let ready = wait_until(Duration::from_secs(60), || {
        let output = run(home.path(), &["channel", "list", "--all", "--json"]);
        if !output.status.success() {
            return false;
        }
        let value = envelope(&output);
        alpha_ids.iter().all(|id| {
            value["data"]["channels"]
                .as_array()
                .is_some_and(|channels| {
                    channels.iter().any(|channel| {
                        channel["remote_channel_id"].as_str() == Some(id.as_str())
                            && channel["profile"].as_str() == Some(ALPHA)
                            && channel["observed"].as_str() == Some("running")
                    })
                })
        }) && beta_ids.iter().all(|id| {
            value["data"]["channels"]
                .as_array()
                .is_some_and(|channels| {
                    channels.iter().any(|channel| {
                        channel["remote_channel_id"].as_str() == Some(id.as_str())
                            && channel["profile"].as_str() == Some(BETA)
                            && channel["observed"].as_str() == Some("running")
                    })
                })
        })
    });
    assert!(ready, "not every synthetic channel reached running");

    // Bind the three transfer channels and write the large bundles.
    let alpha_workspace = private_tempdir();
    let beta_workspace = private_tempdir();
    let alpha_binding = bind(home.path(), alpha_workspace.path(), "alpha-01", ALPHA);
    let beta_binding = bind(home.path(), beta_workspace.path(), "beta-01", BETA);
    let beta_small_binding = bind(home.path(), beta_workspace.path(), "beta-02", BETA);
    write_large_file(
        &alpha_workspace.path().join("large-alpha.bin"),
        LARGE_TRANSFER_BYTES,
    );
    write_large_file(
        &beta_workspace.path().join("large-beta.bin"),
        LARGE_TRANSFER_BYTES,
    );

    // The launching session stays alive while the daemon transfers the bytes,
    // exactly as a long-lived agent host does. A plain `session launch -- ...
    // agent send` would revoke the session when the send command returns, and
    // the deferred upload would be held (F-029's two-phase consent).
    let mut alpha_upload = UploadLauncher::spawn(
        home.path(),
        alpha_workspace.path(),
        &alpha_binding,
        &[
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "large-alpha.bin",
        ],
        &send_payload(&Uuid::new_v4().to_string(), OTHER_AGENT),
    );
    let mut beta_upload = UploadLauncher::spawn(
        home.path(),
        beta_workspace.path(),
        &beta_binding,
        &[
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "large-beta.bin",
        ],
        &send_payload(&Uuid::new_v4().to_string(), OTHER_AGENT),
    );
    for (label, launcher) in [("alpha", &mut alpha_upload), ("beta", &mut beta_upload)] {
        let value = launcher.wait_json(Duration::from_secs(30));
        assert_eq!(
            value["data"]["state"].as_str(),
            Some("uploading"),
            "{label}"
        );
    }

    // Stop alpha-01 while its 150 MiB upload is in flight. Its upload must not
    // publish; the channel stays stopped.
    ok(
        home.path(),
        &["channel", "stop", "alpha-01", "--profile", ALPHA, "--json"],
    );

    // Measure the three control paths while the second large transfer runs.
    let mut service_status = 0u64;
    let mut channel_list = 0u64;
    let mut tui_snapshot = 0u64;
    let mut samples = 0;
    let beta_id = beta_ids[0].clone();
    let started = Instant::now();
    loop {
        let (service_ms, service) = timed(home.path(), &["service", "status"]);
        assert_eq!(service["data"]["state"].as_str(), Some("running"));
        let (list_ms, list) = timed(home.path(), &["channel", "list", "--all", "--json"]);
        let running = list["data"]["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .filter(|channel| channel["observed"].as_str() == Some("running"))
            .count();
        assert!(
            running >= ALPHA_CHANNELS + BETA_CHANNELS - 1,
            "healthy channels stopped serving under transfer load: {running}"
        );
        let tui_ms = measure_tui_snapshot(home.path());
        // Only what was measured while the transfer still ran counts.
        if server_message_count(&database, &beta_id) > 0 {
            break;
        }
        service_status = service_status.max(service_ms);
        channel_list = channel_list.max(list_ms);
        tui_snapshot = tui_snapshot.max(tui_ms);
        samples += 1;
        if samples >= 5 || started.elapsed() >= Duration::from_secs(60) {
            break;
        }
    }
    assert!(
        samples >= 1,
        "the transfer ended before anything was measured beside it"
    );
    let within_target =
        service_status <= TARGET_MS && channel_list <= TARGET_MS && tui_snapshot <= TARGET_MS;

    // A healthy channel keeps moving while the transfer load settles: a small
    // message on beta-02 publishes.
    let small_send = session_run_stdin(
        home.path(),
        beta_workspace.path(),
        &beta_small_binding,
        &["agent", "send", "--stdin", "--json"],
        &send_payload(&Uuid::new_v4().to_string(), OTHER_AGENT),
    );
    let small_value = envelope(&small_send);
    assert!(
        small_send.status.success(),
        "the healthy-channel send failed: {small_value} stderr={}",
        String::from_utf8_lossy(&small_send.stderr)
    );
    assert_eq!(small_value["data"]["state"].as_str(), Some("accepted"));

    // The beta transfer publishes; the stopped alpha transfer does not.
    let beta_local_id = {
        let listed = ok(home.path(), &["channel", "list", "--all", "--json"]);
        channel_row(&listed, "beta-01", BETA)["channel_id"]
            .as_str()
            .expect("beta local channel")
            .to_owned()
    };
    let beta_published = wait_until(Duration::from_secs(90), || {
        server_message_count(&database, &beta_id) > 0
    });
    assert!(
        beta_published,
        "the beta transfer did not publish: local {} server {}",
        local_upload_state(home.path(), &beta_local_id),
        server_upload_state(&database, &beta_id)
    );
    sleep(Duration::from_millis(500));
    assert_eq!(
        server_message_count(&database, &alpha_ids[0]),
        0,
        "a stopped channel published its upload"
    );
    let after_stop = ok(home.path(), &["channel", "list", "--all", "--json"]);
    assert_eq!(
        channel_row(&after_stop, "alpha-01", ALPHA)["desired"].as_str(),
        Some("stopped")
    );
    assert_eq!(
        channel_row(&after_stop, "alpha-01", ALPHA)["observed"].as_str(),
        Some("stopped")
    );

    // The client's spool quota refuses an oversized message before any copy.
    for index in 0..3 {
        write_sparse_file(
            &beta_workspace.path().join(format!("oversized-{index}.bin")),
            200 * MIB as u64,
        );
    }
    let mut quota_args = vec!["agent", "send", "--stdin", "--json"];
    for index in 0..3 {
        quota_args.push("--attach");
        quota_args.push(match index {
            0 => "oversized-0.bin",
            1 => "oversized-1.bin",
            _ => "oversized-2.bin",
        });
    }
    let quota = session_run_stdin(
        home.path(),
        beta_workspace.path(),
        &beta_small_binding,
        &quota_args,
        &send_payload(&Uuid::new_v4().to_string(), OTHER_AGENT),
    );
    assert_eq!(
        quota.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&quota.stdout)
    );
    let quota_value = envelope(&quota);
    assert_eq!(
        quota_value["error"]["code"].as_str(),
        Some("attachment_quota_exceeded")
    );
    let spool_limit = json!({
        "message_quota_bytes": 512 * MIB,
        "scope_bytes": 4u64 * 1024 * 1024 * 1024,
        "refused": true,
        "refusal_code": "attachment_quota_exceeded",
    });

    // Expire alpha's login with a fixture on the stopped server (S7-R11/S8-R11).
    let (_, _, directory) = server.stop_keep_directory();
    {
        let connection =
            rusqlite::Connection::open(directory.path().join("server-data/server.sqlite3"))
                .expect("open stopped server database");
        connection
            .busy_timeout(Duration::from_secs(5))
            .expect("busy timeout");
        connection
            .execute(
                "UPDATE refresh_credentials SET expires_at = '2020-01-01T00:00:00Z'
                 WHERE device_id = ?1",
                [&alpha_device],
            )
            .expect("expire refresh credential");
        connection
            .execute(
                "UPDATE access_tokens SET revoked_at = '2020-01-01T00:00:00Z'
                 WHERE device_id = ?1",
                [&alpha_device],
            )
            .expect("revoke access tokens");
    }
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);

    // Poll the profile state; a server read forces the worker to observe the
    // expired sign-in. No content is written.
    let expired = wait_until(Duration::from_secs(60), || {
        let output = run(home.path(), &["profile", "list", "--all", "--json"]);
        if output.status.success() {
            let value = envelope(&output);
            if profile_row(&value, ALPHA)["observed_state"].as_str() == Some("reauth_required") {
                return true;
            }
        }
        let _ = run(
            home.path(),
            &[
                "roster",
                "--profile",
                ALPHA,
                "--channel",
                "alpha-02",
                "--json",
            ],
        );
        false
    });
    assert!(
        expired,
        "the expired profile never reported reauth_required"
    );
    let after_expiry = ok(home.path(), &["channel", "list", "--all", "--json"]);
    assert_eq!(
        profile_row(&after_expiry, BETA)["observed_state"].as_str(),
        Some("connected"),
        "the other profile must keep working"
    );
    for index in 2..=BETA_CHANNELS {
        let name = format!("beta-{index:02}");
        assert_eq!(
            channel_row(&after_expiry, &name, BETA)["observed"].as_str(),
            Some("running"),
            "{name} stopped when the other profile expired"
        );
    }

    // Re-login resumes only the affected profile's running channels; the
    // explicitly stopped channel stays stopped. A reauth profile is signed out
    // first, exactly as the documented operator flow does.
    ok(home.path(), &["profile", "logout", "--profile", ALPHA]);
    login(home.path(), ALPHA, &origin);
    let resumed = wait_until(Duration::from_secs(60), || {
        let output = run(home.path(), &["channel", "list", "--all", "--json"]);
        if !output.status.success() {
            return false;
        }
        let value = envelope(&output);
        (2..=ALPHA_CHANNELS).all(|index| {
            let name = format!("alpha-{index:02}");
            value["data"]["channels"]
                .as_array()
                .is_some_and(|channels| {
                    channels.iter().any(|channel| {
                        channel["name"].as_str() == Some(name.as_str())
                            && channel["profile"].as_str() == Some(ALPHA)
                            && channel["observed"].as_str() == Some("running")
                    })
                })
        })
    });
    assert!(resumed, "re-login did not resume the affected channels");
    let after_relogin = ok(home.path(), &["channel", "list", "--all", "--json"]);
    assert_eq!(
        channel_row(&after_relogin, "alpha-01", ALPHA)["observed"].as_str(),
        Some("stopped"),
        "the explicitly stopped channel restarted on re-login"
    );
    assert_eq!(
        profile_row(&after_relogin, ALPHA)["observed_state"].as_str(),
        Some("connected")
    );
    assert_eq!(
        server_message_count(&database, &alpha_ids[0]),
        0,
        "the stopped channel's upload published after re-login"
    );

    // Disk-limit record from the server diagnostic; thresholds are informational.
    let disk_check = run(
        home.path(),
        &[
            "serve",
            "--config",
            config.to_str().expect("config"),
            "--check-config",
        ],
    );
    let disk_report = envelope(&disk_check);
    let disk_headroom = disk_report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("disk_headroom"))
        .expect("disk_headroom check");
    assert_eq!(disk_headroom["ok"].as_bool(), Some(true));
    let limits = "alert at 70%, bulk uploads refused with insufficient_storage at 85%";
    assert!(
        disk_headroom.to_string().contains(limits),
        "{disk_headroom}"
    );
    let disk_limit = json!({
        "alert_percent": 70,
        "refuse_percent": 85,
        "check": "ok",
        "refusal_code": "insufficient_storage",
    });

    // Measured backup recovery on the same synthetic server.
    let (_, _, directory) = server.stop_keep_directory();
    let set_root = private_tempdir();
    let created = run(
        home.path(),
        &[
            "backup",
            "create",
            "--config",
            config.to_str().expect("config"),
            "--output",
            set_root.path().to_str().expect("set root"),
            "--json",
        ],
    );
    let created_value = envelope(&created);
    assert!(
        created.status.success(),
        "backup create failed: {created_value} stderr={}",
        String::from_utf8_lossy(&created.stderr)
    );
    let set = PathBuf::from(created_value["data"]["set"].as_str().expect("set path"));
    // Simulate a lost data directory, then restore into the same configuration.
    fs::remove_dir_all(&data_dir).expect("remove data directory");
    let restored = run(
        home.path(),
        &[
            "backup",
            "restore",
            "--config",
            config.to_str().expect("config"),
            "--set",
            set.to_str().expect("set"),
            "--no-independent-deletions",
            "--json",
        ],
    );
    let restored_value = envelope(&restored);
    assert!(
        restored.status.success(),
        "backup restore failed: {restored_value} stderr={}",
        String::from_utf8_lossy(&restored.stderr)
    );
    let recovery_ms = restored_value["data"]["recovery_ms"]
        .as_u64()
        .expect("recovery_ms is recorded");
    let backup_within_target = recovery_ms <= BACKUP_TARGET_MS;
    let _server = TestServer::start(&config, directory);
    wait_until_ready(_server.address);

    let drill = json!({
        "version": 1,
        "profiles": 2,
        "channels": ALPHA_CHANNELS + BETA_CHANNELS,
        "large_transfer_bytes": LARGE_TRANSFER_BYTES,
        "control_latency_ms": {
            "service_status": service_status,
            "channel_list": channel_list,
            "tui_snapshot": tui_snapshot,
        },
        "target_ms": TARGET_MS,
        "within_target": within_target,
        "samples": samples,
        "disk_limit": disk_limit,
        "spool_limit": spool_limit,
        "login_expiry": {
            "reauth_required": true,
            "resumed_channels": ALPHA_CHANNELS - 1,
            "stopped_channel_stayed_stopped": true,
            "other_profile_kept_working": true,
        },
        "stopped_channel": {
            "upload_published": false,
            "desired": "stopped",
            "observed": "stopped",
        },
        "healthy_channels_moving": true,
        "backup_recovery_ms": recovery_ms,
        "backup_target_ms": BACKUP_TARGET_MS,
        "backup_within_target": backup_within_target,
    });
    let text = serde_json::to_string_pretty(&drill).expect("drill JSON");
    for forbidden in [
        "alpha-01",
        "beta-01",
        home.path().to_str().expect("home"),
        data_dir.to_str().expect("data dir"),
        &origin,
        &admin_token,
        AGENT,
        OTHER_AGENT,
    ] {
        assert!(
            !text.contains(forbidden),
            "the drill record leaked {forbidden:?}"
        );
    }
    eprintln!("drills.json {text}");
    let drill_file = home.path().join("drills.json");
    fs::write(&drill_file, text.as_bytes()).expect("write drills.json");
    #[cfg(unix)]
    fs::set_permissions(&drill_file, fs::Permissions::from_mode(0o600)).expect("chmod drill");
    let stored: Value =
        serde_json::from_slice(&fs::read(&drill_file).expect("read drill")).expect("drill");
    assert_eq!(stored["channels"].as_u64(), Some(25));
    assert_eq!(stored["profiles"].as_u64(), Some(2));
    assert_eq!(stored["target_ms"].as_u64(), Some(250));
    assert_eq!(stored["backup_target_ms"].as_u64(), Some(60_000));
    assert!(
        stored["control_latency_ms"]["service_status"]
            .as_u64()
            .is_some()
    );
    assert!(
        stored["control_latency_ms"]["channel_list"]
            .as_u64()
            .is_some()
    );
    assert!(
        stored["control_latency_ms"]["tui_snapshot"]
            .as_u64()
            .is_some()
    );
    assert!(stored["backup_recovery_ms"].as_u64().is_some());

    daemon.stop();
}
