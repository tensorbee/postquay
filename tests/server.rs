//! Integration tests for the real `postquay serve` binary.
//!
//! These tests spawn the production binary with a temporary configuration,
//! read the single JSON readiness line, exercise the public health routes and
//! stop the process with SIGTERM (Unix) or an abrupt kill. The crash recovery
//! of the append path is a unit test because integration tests cannot reach the
//! internal writer channel.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(15);
const SERVER_SCHEMA: u64 = 44;

/// A temporary directory that also satisfies the server's owner-only data
/// directory requirement. `tempfile` uses the process umask, which may allow
/// group or other access.
fn private_tempdir() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("temp dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod temp dir");
    }
    directory
}

fn auth_section() -> &'static str {
    "[auth]\naccess_token_ttl_seconds = 900\n"
}

fn config_text(data_dir: &Path, listen: &str) -> String {
    // A TOML literal string keeps Windows backslashes intact.
    format!(
        "[server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n{}",
        data_dir.display(),
        auth_section()
    )
}

fn write_config(directory: &Path, listen: &str) -> PathBuf {
    let path = directory.join("server.toml");
    std::fs::write(&path, config_text(directory, listen)).expect("write config");
    path
}

struct Server {
    child: Child,
    address: SocketAddr,
    readiness: Value,
    stderr: Option<ChildStderr>,
}

fn start_server(config: PathBuf) -> Server {
    start_server_args(&["--config", config.to_str().expect("config path")])
}

fn start_server_args(args: &[&str]) -> Server {
    struct StartGuard(Option<Child>);
    impl Drop for StartGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take()
                && child.try_wait().ok().flatten().is_none()
            {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let mut guard = StartGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .arg("serve")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the server"),
    ));
    let stdout = guard
        .0
        .as_mut()
        .expect("guarded child")
        .stdout
        .take()
        .expect("server stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = reader.read_line(&mut line).expect("read readiness line");
    if read == 0 {
        let mut child = guard.0.take().expect("guarded child");
        let status = child.wait().expect("wait for the server");
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        panic!("server exited before printing readiness ({status:?}): {stderr}");
    }

    let readiness: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|error| panic!("invalid readiness line {line:?}: {error}"));
    assert_eq!(
        readiness["ready"].as_bool(),
        Some(true),
        "readiness line: {readiness}"
    );
    assert_eq!(
        readiness["schema_version"].as_u64(),
        Some(SERVER_SCHEMA),
        "readiness line: {readiness}"
    );
    let address: SocketAddr = readiness["listen"]
        .as_str()
        .expect("listen string")
        .parse()
        .expect("socket address");

    let mut child = guard.0.take().expect("guarded child");
    Server {
        stderr: child.stderr.take(),
        child,
        address,
        readiness,
    }
}

impl Server {
    fn stop_gracefully(mut self) -> (Option<ExitStatus>, String) {
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        let status = wait_timeout(&mut self.child, WAIT);
        let stderr = self
            .stderr
            .take()
            .map(|mut pipe| {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
            .unwrap_or_default();
        (status, stderr)
    }

    fn kill(mut self) -> Option<ExitStatus> {
        let _ = self.child.kill();
        wait_timeout(&mut self.child, WAIT)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn wait_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn raw_request(address: SocketAddr, request: &[u8]) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(address).ok()?;
    stream.set_read_timeout(Some(WAIT)).ok()?;
    stream.set_write_timeout(Some(WAIT)).ok()?;
    let _ = stream.write_all(request);
    let mut response = Vec::new();
    stream.read_to_end(&mut response).ok()?;
    let text = String::from_utf8_lossy(&response).into_owned();
    let status = text
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    let body = text.split("\r\n\r\n").nth(1).unwrap_or_default().to_owned();
    Some((status, body))
}

fn get(address: SocketAddr, path: &str) -> Option<(u16, String)> {
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    raw_request(address, request.as_bytes())
}

fn wait_until_ready(address: SocketAddr) {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some((status, body)) = get(address, "/readyz")
            && status == 200
            && body.contains("\"ready\"")
        {
            return;
        }
        if Instant::now() >= deadline {
            panic!("server did not become ready at {address}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn run_serve(config: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["serve", "--config"])
        .arg(config)
        .stdin(Stdio::null())
        .output()
        .expect("run the server")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn assert_refused(output: &Output, exit_code: i32, code: &str) {
    assert_eq!(output.status.code(), Some(exit_code), "status");
    let value = envelope(output);
    assert_eq!(value["ok"].as_bool(), Some(false));
    assert_eq!(value["error"]["code"].as_str(), Some(code));
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("\"ready\":true"),
        "a refused startup must not print a readiness line"
    );
}

fn journal_mode(database: &Path) -> String {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    let mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode");
    mode.to_lowercase()
}

#[test]
fn serve_reports_readiness_and_health() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");
    let server = start_server(config);

    // The readiness line is the first stdout line; it was consumed by
    // start_server and validated there.
    assert!(server.readiness["listen"].as_str().is_some());

    wait_until_ready(server.address);

    let (status, body) = get(server.address, "/livez").expect("livez response");
    assert_eq!(status, 200);
    let livez: Value = serde_json::from_str(&body).expect("livez body");
    assert_eq!(livez["status"].as_str(), Some("ok"));

    let (status, body) = get(server.address, "/readyz").expect("readyz response");
    assert_eq!(status, 200);
    let readyz: Value = serde_json::from_str(&body).expect("readyz body");
    assert_eq!(readyz["status"].as_str(), Some("ready"));

    let (status, body) = get(server.address, "/v1/session").expect("session response");
    assert_eq!(status, 401, "tenant routes require a bearer token");
    let session: Value = serde_json::from_str(&body).expect("session body");
    assert_eq!(session["error"]["code"].as_str(), Some("invalid_token"));

    let (status, stderr) = server.stop_gracefully();
    #[cfg(unix)]
    {
        let status = status.expect("server exited");
        assert_eq!(status.code(), Some(0), "clean SIGTERM exit: {stderr}");
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        let _ = stderr;
    }
}

#[test]
fn serve_init_creates_a_server_and_issues_one_first_operator_link() {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let data = directory.path().join("data");
    let config_arg = config.to_str().expect("config path");
    let args = [
        "--init",
        "--config",
        config_arg,
        "--data-dir",
        data.to_str().expect("data path"),
        "--listen",
        "127.0.0.1:0",
        "--organisation",
        "Fixture Fleet",
        "--name",
        "Fixture Operator",
    ];
    let server = start_server_args(&args);
    wait_until_ready(server.address);
    assert!(data.join("server.sqlite3").is_file());
    assert!(run_check_config(&config).status.success());
    let original = std::fs::read(&config).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let listen = server.address;
    let (_, first) = server.stop_gracefully();
    let join = format!(
        "First operator join link: http://localhost:{}/join/",
        listen.port()
    );
    assert_eq!(
        first.lines().filter(|line| line.starts_with(&join)).count(),
        1
    );
    let restarted = start_server_args(&args);
    wait_until_ready(restarted.address);
    let (_, second) = restarted.stop_gracefully();
    assert!(!second.contains("First operator join link:"));
    assert_eq!(std::fs::read(&config).unwrap(), original);
}

#[test]
fn serve_rejects_invalid_configuration() {
    let directory = private_tempdir();

    let missing = directory.path().join("absent.toml");
    assert_refused(&run_serve(&missing), 2, "config_unreadable");

    // A configuration from an OpenID server says what to change.
    let openid = directory.path().join("openid.toml");
    std::fs::write(
        &openid,
        format!(
            "[server]\ndata_dir = '{}'\n[auth]\nissuer = \"https://id.example.test\"\n",
            directory.path().display()
        ),
    )
    .expect("write");
    let refused = run_serve(&openid);
    assert_refused(&refused, 2, "invalid_config");
    assert!(String::from_utf8_lossy(&refused.stdout).contains("postquay server invite"));

    let malformed = directory.path().join("malformed.toml");
    std::fs::write(&malformed, "this is not toml").expect("write");
    assert_refused(&run_serve(&malformed), 2, "invalid_config");

    let unknown = directory.path().join("unknown.toml");
    std::fs::write(
        &unknown,
        format!(
            "[server]\ndata_dir = '{}'\nclient_secret = 'secret'\n{}",
            directory.path().display(),
            auth_section()
        ),
    )
    .expect("write");
    assert_refused(&run_serve(&unknown), 2, "invalid_config");

    let relative = directory.path().join("relative.toml");
    std::fs::write(
        &relative,
        format!("[server]\ndata_dir = 'relative/path'\n{}", auth_section()),
    )
    .expect("write");
    assert_refused(&run_serve(&relative), 2, "invalid_config");

    let non_loopback = directory.path().join("non-loopback.toml");
    std::fs::write(
        &non_loopback,
        format!(
            "[server]\nlisten = \"0.0.0.0:8787\"\ndata_dir = '{}'\n{}",
            directory.path().display(),
            auth_section()
        ),
    )
    .expect("write");
    assert_refused(&run_serve(&non_loopback), 2, "non_loopback_listener");

    let bad_listen = directory.path().join("bad-listen.toml");
    std::fs::write(
        &bad_listen,
        format!(
            "[server]\nlisten = \"localhost:8787\"\ndata_dir = '{}'\n{}",
            directory.path().display(),
            auth_section()
        ),
    )
    .expect("write");
    assert_refused(&run_serve(&bad_listen), 2, "invalid_listen_address");
}

#[test]
fn serve_refuses_unversioned_newer_and_foreign_databases() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");

    let database = directory.path().join("server.sqlite3");

    // Unversioned but nonempty.
    let connection = rusqlite::Connection::open(&database).expect("open");
    connection
        .execute_batch("CREATE TABLE unrelated (x INTEGER)")
        .expect("table");
    drop(connection);
    assert_refused(&run_serve(&config), 1, "unversioned_nonempty");
    assert_eq!(
        journal_mode(&database),
        "delete",
        "refusal must not modify the database"
    );

    // Newer schema.
    let connection = rusqlite::Connection::open(&database).expect("open");
    connection
        .execute_batch("PRAGMA user_version = 99; PRAGMA application_id = 1347507030;")
        .expect("version");
    drop(connection);
    assert_refused(&run_serve(&config), 1, "unsupported_schema");
    assert_eq!(
        journal_mode(&database),
        "delete",
        "refusal must not modify the database"
    );

    // Foreign application identifier.
    let connection = rusqlite::Connection::open(&database).expect("open");
    connection
        .execute_batch("PRAGMA user_version = 1; PRAGMA application_id = 1234;")
        .expect("foreign");
    drop(connection);
    assert_refused(&run_serve(&config), 1, "foreign_database");
    assert_eq!(
        journal_mode(&database),
        "delete",
        "refusal must not modify the database"
    );
}

#[test]
fn serve_enforces_the_request_body_limit() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");
    let server = start_server(config);
    wait_until_ready(server.address);

    let body = vec![b'x'; 140_000];
    let mut request = format!(
        "POST /livez HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        server.address,
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);

    let (status, _) = raw_request(server.address, &request).expect("body limit response");
    assert_eq!(status, 413, "oversized requests are refused");

    let (status, _) = get(server.address, "/livez").expect("server still alive");
    assert_eq!(status, 200);

    let _ = server.stop_gracefully();
}

#[test]
fn serve_logs_do_not_include_request_content() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");
    let server = start_server(config);
    wait_until_ready(server.address);

    let (status, _) =
        get(server.address, "/livez?token=SECRET123&invite=SECRET456").expect("query response");
    assert_eq!(status, 200);

    let body = "SECRETBODY";
    let request = format!(
        "POST /livez HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer SECRET789\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        server.address,
        body.len()
    );
    let _ = raw_request(server.address, request.as_bytes());

    let (_, stderr) = server.stop_gracefully();
    assert!(
        stderr.contains("/livez"),
        "route template is logged: {stderr:?}"
    );
    for secret in [
        "SECRET123",
        "SECRET456",
        "SECRET789",
        "SECRETBODY",
        "token=",
    ] {
        assert!(!stderr.contains(secret), "logs leaked {secret}: {stderr:?}");
    }
}

#[test]
fn serve_recovers_after_abrupt_termination() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");
    let server = start_server(config.clone());
    wait_until_ready(server.address);

    let status = server.kill();
    assert!(
        status.map(|status| !status.success()).unwrap_or(true),
        "the first server was terminated abruptly"
    );

    let restarted = start_server(config.clone());
    wait_until_ready(restarted.address);
    assert_eq!(
        restarted.readiness["schema_version"].as_u64(),
        Some(SERVER_SCHEMA)
    );
    let (status, body) = get(restarted.address, "/readyz").expect("readyz after restart");
    assert_eq!(status, 200);
    assert!(body.contains("\"ready\""));

    let _ = restarted.stop_gracefully();
}

#[test]
fn serve_refuses_an_insecure_data_directory() {
    let directory = private_tempdir();
    let file = directory.path().join("not-a-directory");
    std::fs::write(&file, b"synthetic").expect("write");
    let config = directory.path().join("insecure.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n{}",
            file.display(),
            auth_section()
        ),
    )
    .expect("write");
    assert_refused(&run_serve(&config), 1, "insecure_data_dir");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wide = directory.path().join("group-accessible");
        std::fs::create_dir(&wide).expect("data dir");
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let wide_config = directory.path().join("wide.toml");
        std::fs::write(
            &wide_config,
            format!(
                "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n{}",
                wide.display(),
                auth_section()
            ),
        )
        .expect("write");
        assert_refused(&run_serve(&wide_config), 1, "insecure_data_dir");
        assert_eq!(
            std::fs::metadata(&wide)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "the existing directory mode is not changed silently"
        );
    }
}

#[test]
fn serve_refuses_a_second_writer_for_the_same_data_directory() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");
    let server = start_server(config);
    wait_until_ready(server.address);

    // A separate configuration and listener still targets the same data
    // directory. The lock must refuse it before it binds, migrates or opens
    // the database.
    let second = private_tempdir();
    let second_config = second.path().join("server.toml");
    std::fs::write(&second_config, config_text(directory.path(), "127.0.0.1:0"))
        .expect("write second config");
    assert_refused(&run_serve(&second_config), 1, "data_dir_locked");

    assert!(
        directory.path().join("server.lock").is_file(),
        "the lock file is created in the data directory"
    );
    assert_eq!(
        journal_mode(&directory.path().join("server.sqlite3")),
        "wal",
        "the refused instance must not modify the database"
    );
    let (status, body) = get(server.address, "/readyz").expect("first server still ready");
    assert_eq!(status, 200);
    assert!(body.contains("\"ready\""));

    let _ = server.stop_gracefully();
}

#[test]
fn serve_releases_the_data_directory_lock_after_sigkill() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");
    let server = start_server(config.clone());
    wait_until_ready(server.address);

    let lock_path = directory.path().join("server.lock");
    assert!(lock_path.is_file(), "the first server holds the lock file");

    let status = server.kill();
    assert!(
        status.map(|status| !status.success()).unwrap_or(true),
        "the first server was terminated abruptly"
    );
    assert!(
        lock_path.is_file(),
        "a stale lock file is never deleted based on a stale PID"
    );

    let restarted = start_server(config);
    wait_until_ready(restarted.address);
    let _ = restarted.stop_gracefully();
}

#[test]
fn serve_reports_a_bind_failure() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");
    let server = start_server(config);
    wait_until_ready(server.address);

    let second_directory = private_tempdir();
    let second_config = write_config(second_directory.path(), &server.address.to_string());
    assert_refused(&run_serve(&second_config), 1, "bind_failed");

    let _ = server.stop_gracefully();
}

#[cfg(unix)]
#[test]
fn serve_sigterm_after_uptime_exits_cleanly() {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\nshutdown_timeout_seconds = 1\n{}",
            directory.path().display(),
            auth_section()
        ),
    )
    .expect("write");
    let server = start_server(config);
    wait_until_ready(server.address);

    // The shutdown budget is measured from the signal, not from startup.
    std::thread::sleep(Duration::from_secs(2));
    let (status, stderr) = server.stop_gracefully();
    let status = status.expect("server exited");
    assert_eq!(
        status.code(),
        Some(0),
        "clean SIGTERM exit after uptime: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn serve_sigterm_exits_cleanly() {
    let directory = private_tempdir();
    let config = write_config(directory.path(), "127.0.0.1:0");
    let server = start_server(config);
    wait_until_ready(server.address);

    let (status, stderr) = server.stop_gracefully();
    let status = status.expect("server exited");
    assert_eq!(status.code(), Some(0), "SIGTERM clean exit: {stderr}");
}

/// The ready line promises an ordered stop, however soon the signal follows.
#[cfg(unix)]
#[test]
fn a_signal_right_after_the_ready_line_still_exits_cleanly() {
    use std::io::BufRead;
    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    for _ in 0..40 {
        let directory = private_tempdir();
        let config = write_config(directory.path(), "127.0.0.1:0");
        let mut child = ChildGuard(Some(
            Command::new(env!("CARGO_BIN_EXE_postquay"))
                .args(["serve", "--config"])
                .arg(&config)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn"),
        ));
        let mut line = String::new();
        std::io::BufReader::new(
            child
                .0
                .as_mut()
                .expect("child")
                .stdout
                .take()
                .expect("stdout"),
        )
        .read_line(&mut line)
        .expect("ready line");
        assert!(line.contains("\"ready\":true"), "{line}");
        let pid = child.0.as_ref().expect("child").id() as i32;
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let status = wait_timeout(child.0.as_mut().expect("child"), WAIT)
            .expect("server did not exit within timeout after SIGTERM");
        child.0 = None;
        assert_eq!(status.code(), Some(0));
    }
}

fn run_check_config(config: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["serve", "--config"])
        .arg(config)
        .arg("--check-config")
        .stdin(Stdio::null())
        .output()
        .expect("run serve --check-config")
}

fn check_report(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid check-config report {stdout:?}: {error}"))
}

fn check_item<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|item| item["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("missing check {name}: {report}"))
}

fn user_version(database: &Path) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user version")
}

#[test]
fn check_config_is_read_only_and_never_binds() {
    let directory = private_tempdir();
    // Hold the configured address so any bind attempt would fail. A successful
    // read-only check therefore proves the diagnostic never binds.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let address = listener.local_addr().expect("address");
    let config = write_config(directory.path(), &address.to_string());

    let output = run_check_config(&config);
    assert_eq!(
        output.status.code(),
        Some(0),
        "check-config failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = check_report(&output);
    assert_eq!(report["ok"].as_bool(), Some(true), "{report}");
    for name in [
        "config",
        "data_dir",
        "database",
        "lock",
        "files_dir",
        "stage_dir",
        "maintenance_dir",
        "disk_headroom",
    ] {
        assert_eq!(
            check_item(&report, name)["ok"].as_bool(),
            Some(true),
            "{name}: {report}"
        );
    }
    assert!(
        !directory.path().join("server.lock").exists(),
        "the diagnostic must not create the lock"
    );
    assert!(
        !directory.path().join("server.sqlite3").exists(),
        "the diagnostic must not create or migrate the database"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("\"ready\":true"),
        "the diagnostic must not print a readiness line"
    );
    drop(listener);
}

#[test]
fn check_config_refuses_invalid_configuration_with_exit_two() {
    let directory = private_tempdir();
    let missing = directory.path().join("absent.toml");
    let output = run_check_config(&missing);
    assert_eq!(output.status.code(), Some(2));
    let report = check_report(&output);
    assert_eq!(report["ok"].as_bool(), Some(false));
    assert_eq!(
        check_item(&report, "config")["code"].as_str(),
        Some("config_unreadable")
    );

    let relative = directory.path().join("relative.toml");
    std::fs::write(
        &relative,
        format!("[server]\ndata_dir = 'relative/path'\n{}", auth_section()),
    )
    .expect("write");
    let output = run_check_config(&relative);
    assert_eq!(output.status.code(), Some(2));
    let report = check_report(&output);
    assert_eq!(
        check_item(&report, "config")["code"].as_str(),
        Some("invalid_config")
    );
}

#[test]
fn check_config_refuses_a_missing_data_directory_without_creating_it() {
    let directory = private_tempdir();
    let absent = directory.path().join("absent-data");
    let config = directory.path().join("server.toml");
    std::fs::write(&config, config_text(&absent, "127.0.0.1:0")).expect("write");

    let output = run_check_config(&config);
    assert_eq!(output.status.code(), Some(1));
    let report = check_report(&output);
    assert_eq!(report["ok"].as_bool(), Some(false));
    let data_dir = check_item(&report, "data_dir");
    assert_eq!(data_dir["ok"].as_bool(), Some(false));
    assert_eq!(data_dir["code"].as_str(), Some("data_dir_missing"));
    assert!(
        !absent.exists(),
        "the diagnostic must not create the data directory"
    );
}

#[cfg(unix)]
#[test]
fn check_config_refuses_a_group_readable_data_directory() {
    use std::os::unix::fs::PermissionsExt;
    let directory = private_tempdir();
    let data = directory.path().join("wide-data");
    std::fs::create_dir(&data).expect("data dir");
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o750)).expect("chmod");
    let config = directory.path().join("server.toml");
    std::fs::write(&config, config_text(&data, "127.0.0.1:0")).expect("write");

    let output = run_check_config(&config);
    assert_eq!(output.status.code(), Some(1));
    let report = check_report(&output);
    let data_dir = check_item(&report, "data_dir");
    assert_eq!(data_dir["ok"].as_bool(), Some(false));
    assert_eq!(data_dir["code"].as_str(), Some("insecure_data_dir"));
    assert_eq!(
        std::fs::metadata(&data)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o750,
        "the diagnostic must not change an existing mode"
    );
    assert!(!data.join("server.lock").exists());
    assert!(!data.join("server.sqlite3").exists());
}

#[test]
fn check_config_refuses_a_newer_schema_without_modifying_it() {
    let directory = private_tempdir();
    let data = directory.path().join("data");
    std::fs::create_dir(&data).expect("data dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let database = data.join("server.sqlite3");
    let connection = rusqlite::Connection::open(&database).expect("open database");
    connection
        .execute_batch("PRAGMA user_version = 99; PRAGMA application_id = 1347507030;")
        .expect("newer schema");
    drop(connection);

    let config = directory.path().join("server.toml");
    std::fs::write(&config, config_text(&data, "127.0.0.1:0")).expect("write");
    let output = run_check_config(&config);
    assert_eq!(output.status.code(), Some(1));
    let report = check_report(&output);
    let database_check = check_item(&report, "database");
    assert_eq!(database_check["ok"].as_bool(), Some(false));
    assert_eq!(database_check["code"].as_str(), Some("unsupported_schema"));
    assert_eq!(user_version(&database), 99, "the database is not modified");
    assert_eq!(
        journal_mode(&database),
        "delete",
        "no WAL sidecar is created"
    );
    assert!(!data.join("server.lock").exists());
}

#[cfg(unix)]
#[test]
fn check_config_refuses_a_symlinked_database() {
    use std::os::unix::fs::PermissionsExt;
    let directory = private_tempdir();
    let data = directory.path().join("data");
    std::fs::create_dir(&data).expect("data dir");
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let target = directory.path().join("elsewhere");
    std::fs::write(&target, b"synthetic").expect("target");
    std::os::unix::fs::symlink(&target, data.join("server.sqlite3")).expect("symlink");
    let config = directory.path().join("server.toml");
    std::fs::write(&config, config_text(&data, "127.0.0.1:0")).expect("write");

    let output = run_check_config(&config);
    assert_eq!(output.status.code(), Some(1));
    let report = check_report(&output);
    let database_check = check_item(&report, "database");
    assert_eq!(database_check["ok"].as_bool(), Some(false));
    assert_eq!(database_check["code"].as_str(), Some("insecure_data_dir"));
}

#[cfg(unix)]
#[test]
fn check_config_reports_a_lock_file_without_acquiring_or_changing_it() {
    use std::os::unix::fs::PermissionsExt;
    let directory = private_tempdir();
    let data = directory.path().join("data");
    std::fs::create_dir(&data).expect("data dir");
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let lock = data.join("server.lock");
    std::fs::write(&lock, b"").expect("lock file");
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    let config = directory.path().join("server.toml");
    std::fs::write(&config, config_text(&data, "127.0.0.1:0")).expect("write");

    let output = run_check_config(&config);
    assert_eq!(output.status.code(), Some(0));
    let report = check_report(&output);
    let lock_check = check_item(&report, "lock");
    assert_eq!(lock_check["ok"].as_bool(), Some(true));
    let detail = lock_check["detail"].as_str().expect("detail");
    assert!(detail.contains("0644"), "reported mode: {detail}");
    assert_eq!(
        std::fs::metadata(&lock)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o644,
        "the diagnostic must not change the lock mode"
    );
}
