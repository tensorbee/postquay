//! Test-only harness for spawning the real `postquay serve` binary with a
//! disposable data directory. People join through one-use invites that the
//! server's own command line prints. No real keyring or user data is involved.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const WAIT: Duration = Duration::from_secs(15);

pub struct OrganisationSeed<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub admin: &'a str,
}

pub fn private_tempdir() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("temp dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod temp dir");
    }
    directory
}

pub fn config_text(
    data_dir: &Path,
    listen: &str,
    organisations: &[OrganisationSeed<'_>],
) -> String {
    config_text_with_access_ttl(data_dir, listen, organisations, 900)
}

/// The same configuration with a short access-token lifetime, so a real-binary
/// test can observe the socket closing at expiry without an environment hook
/// (ruling R1).
pub fn config_text_with_access_ttl(
    data_dir: &Path,
    listen: &str,
    organisations: &[OrganisationSeed<'_>],
    access_token_ttl_seconds: u64,
) -> String {
    let mut text = format!(
        "public_origin = \"https://comms.example.test\"\n\
         [server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
         disk_refuse_percent = 100\n\
         [auth]\n\
         access_token_ttl_seconds = {access_token_ttl_seconds}\n\
         refresh_token_ttl_seconds = 2592000\n",
        data_dir.display()
    );
    for organisation in organisations {
        text.push_str(&format!(
            "[[organisations]]\nid = \"{}\"\nname = \"{}\"\n\
             admin = \"{}\"\n",
            organisation.id, organisation.name, organisation.admin
        ));
    }
    text
}

pub struct TestServer {
    child: Child,
    pub address: SocketAddr,
    pub directory: Option<tempfile::TempDir>,
    /// The single readiness line printed before serving (F-042 reports
    /// `deletions_applied` and `deletions_unverified`).
    pub readiness: Value,
    stderr: Option<JoinHandle<String>>,
}

impl TestServer {
    pub fn start(config: &Path, directory: tempfile::TempDir) -> Self {
        let (child, stderr, address, readiness) = spawn_server(config);
        Self {
            stderr,
            child,
            address,
            directory: Some(directory),
            readiness,
        }
    }

    #[allow(dead_code)] // Not every suite needs it.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn database(&self) -> PathBuf {
        self.directory
            .as_ref()
            .expect("server directory")
            .path()
            .join("server.sqlite3")
    }

    /// Open this server's SQLite database with a 5 s busy timeout.
    #[allow(dead_code)]
    pub fn open_db(&self) -> rusqlite::Connection {
        open_db(self.database())
    }

    /// Pin the bound loopback address as `public_origin` in both
    /// `server_settings` (for live invitation minting) and `server.toml` (so
    /// subsequent restarts bind the same port without an initial port race).
    pub fn pin_origin(&self, config: &Path) -> String {
        let origin = format!("http://{}", self.address);
        self.pin_origin_as(config, &origin);
        origin
    }

    /// Like `pin_origin`, when clients reach the server through a proxy origin.
    pub fn pin_origin_as(&self, config: &Path, origin: &str) {
        let text = std::fs::read_to_string(config).expect("read server.toml");
        let mut saw_origin = false;
        let mut lines: Vec<String> = text
            .lines()
            .map(|line| {
                let replaced = line.replace(
                    "listen = \"127.0.0.1:0\"",
                    &format!("listen = \"{}\"", self.address),
                );
                if replaced.trim_start().starts_with("public_origin") {
                    saw_origin = true;
                    format!("public_origin = \"{origin}\"")
                } else {
                    replaced
                }
            })
            .collect();
        if !saw_origin {
            lines.insert(0, format!("public_origin = \"{origin}\""));
        }
        let with_origin = format!("{}\n", lines.join("\n"));
        std::fs::write(config, with_origin).expect("write server.toml");
        let db = self.open_db();
        db.execute(
            "INSERT OR REPLACE INTO server_settings (name, value, updated_at)
             VALUES ('public_origin', ?1, '2026-01-01T00:00:00Z')",
            rusqlite::params![origin],
        )
        .expect("update server_settings public_origin");
    }

    fn stop_process(&mut self) -> (Option<ExitStatus>, String) {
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
            .map(|log| log.join().unwrap_or_default())
            .unwrap_or_default();
        (status, stderr)
    }

    pub fn stop_gracefully(mut self) -> (Option<ExitStatus>, String) {
        self.stop_process()
    }

    /// Stop the process and return the data directory so a test can inspect or
    /// repair the database before restarting.
    pub fn stop_keep_directory(mut self) -> (Option<ExitStatus>, String, tempfile::TempDir) {
        let (status, stderr) = self.stop_process();
        let directory = self.directory.take().expect("server directory");
        (status, stderr, directory)
    }

    pub fn kill(mut self) -> Option<ExitStatus> {
        let _ = self.child.kill();
        wait_timeout(&mut self.child, WAIT)
    }

    /// Stop the process and start a new one on the same data directory and
    /// configuration, proving persisted state survives a restart.
    pub fn restart(mut self) -> Self {
        self.stop_process();
        self.stderr = None;
        let directory = self.directory.as_ref().expect("server directory");
        let config = directory.path().join("server.toml");
        let (child, stderr, address, readiness) = spawn_server(&config);
        self.child = child;
        self.address = address;
        self.readiness = readiness;
        self.stderr = stderr;
        wait_until_ready(address);
        self
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct SpawnGuard(Option<Child>);

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take()
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_server(config: &Path) -> (Child, Option<JoinHandle<String>>, SocketAddr, Value) {
    let mut guard = SpawnGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["serve", "--config"])
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the server"),
    ));
    let child = guard.0.as_mut().expect("guarded child");
    let stdout = child.stdout.take().expect("server stdout");
    let stderr_handle = read_log(child);
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = reader.read_line(&mut line).expect("read readiness line");
    if read == 0 {
        let mut child = guard.0.take().expect("guarded child");
        let status = child.wait().expect("wait for the server");
        let stderr = stderr_handle
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();
        panic!("server exited before printing readiness ({status:?}): {stderr}");
    }
    let readiness: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|error| panic!("invalid readiness line {line:?}: {error}"));
    assert_eq!(
        readiness["ready"].as_bool(),
        Some(true),
        "unexpected readiness line: {line:?}"
    );
    assert_eq!(readiness["schema_version"].as_u64(), Some(51));
    assert!(
        readiness
            .get("deletions_applied")
            .and_then(Value::as_u64)
            .is_some(),
        "the readiness line reports applied deletion records: {line:?}"
    );
    assert!(
        readiness["deletions_unverified"].is_boolean(),
        "the readiness line reports deletion provenance: {line:?}"
    );
    let address: SocketAddr = readiness["listen"]
        .as_str()
        .expect("listen string")
        .parse()
        .expect("socket address");
    remember(address, config);
    (
        guard.0.take().expect("guarded child"),
        stderr_handle,
        address,
        readiness,
    )
}

/// The configuration of every server this test process started, by address.
static CONFIGS: LazyLock<Mutex<HashMap<SocketAddr, PathBuf>>> = LazyLock::new(Mutex::default);

/// Note where a running server's configuration is, so `invite` and `approve`
/// can reach it. `TestServer` does this itself.
pub fn remember(address: SocketAddr, config: &Path) {
    CONFIGS
        .lock()
        .expect("server configurations")
        .insert(address, config.to_owned());
}

fn config_at(address: SocketAddr) -> PathBuf {
    CONFIGS
        .lock()
        .expect("server configurations")
        .get(&address)
        .cloned()
        .unwrap_or_else(|| panic!("no test server at {address}"))
}

/// Run one `postquay server` command against a running test server, as its
/// operator would.
pub fn operator(address: SocketAddr, args: &[&str]) -> Value {
    let config = config_at(address);
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .arg("server")
        .args(args)
        .arg("--json")
        .arg("--config")
        .arg(config)
        .output()
        .expect("run the server command");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        !text.contains('\u{202e}'),
        "it would turn a terminal around"
    );
    let value: Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {text:?}: {error}"));
    assert!(output.status.success(), "server {args:?} failed: {value}");
    value["data"].clone()
}

/// A fresh one-use invite code for a member, who is added if they are new.
/// With several organisations on the server, name the one meant or the person's
/// own is used, else the first.
pub fn invite<'a>(
    address: SocketAddr,
    name: &str,
    organisation: impl Into<Option<&'a str>>,
) -> String {
    let mut args = vec!["invite", name];
    let own;
    match organisation.into() {
        Some(organisation) => args.extend(["--organisation", organisation]),
        None => {
            own = organisation_of(address, name);
            args.extend(["--organisation", &own]);
        }
    }
    let data = operator(address, &args);
    let link = data["link"].as_str().expect("invite link");
    link.rsplit('/').next().expect("invite code").to_owned()
}

fn organisation_of(address: SocketAddr, name: &str) -> String {
    let config = config_at(address);
    let config: toml::Table = std::fs::read_to_string(config)
        .expect("read the server configuration")
        .parse()
        .expect("server configuration");
    let database =
        Path::new(config["server"]["data_dir"].as_str().expect("data_dir")).join("server.sqlite3");
    open_db(database)
        .query_row(
            "SELECT o.org_id FROM organisations o
             LEFT JOIN org_memberships m ON m.org_id = o.org_id AND m.state = 'active'
                  AND m.account_id = (SELECT account_id FROM accounts WHERE subject = ?1)
             ORDER BY m.account_id IS NULL, o.rowid LIMIT 1",
            [name],
            |row| row.get(0),
        )
        .expect("an organisation")
}

/// The link `postquay connect` takes, for a server reached at its own address.
pub fn invite_link(origin: &str, name: &str) -> String {
    let address = origin
        .rsplit('/')
        .next()
        .and_then(|host| host.parse().ok())
        .expect("a loopback origin");
    format!("{origin}/join/{}", invite(address, name, None))
}

/// Run a client command the way a person does: if it asks for an approval,
/// approve what its link names and run the same command once more.
pub fn approved_run(run: impl Fn() -> Output) -> Output {
    let output = run();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let Some(link) = value["error"]["details"]["approval_url"].as_str() else {
        return output;
    };
    let port = link
        .split('/')
        .nth(2)
        .and_then(|host| host.rsplit(':').next())
        .and_then(|port| port.parse().ok())
        .expect("a loopback approval link");
    approve(SocketAddr::from(([127, 0, 0, 1], port)), link);
    run()
}

/// Approve one refused action as the operator, given its approval link or ID.
pub fn approve(address: SocketAddr, approval: &str) {
    operator(address, &["approve", approval]);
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

pub fn wait_until_ready(address: SocketAddr) {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(response) = ureq::get(&format!("http://{address}/readyz")).call()
            && response.status() == 200
        {
            return;
        }
        if Instant::now() >= deadline {
            panic!("server did not become ready at {address}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Read the log all the time. A server that cannot write its log stops
/// answering, which a pipe that nobody reads does to it after 64 KB.
fn read_log(child: &mut Child) -> Option<JoinHandle<String>> {
    let mut pipe = child.stderr.take()?;
    Some(std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = pipe.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    }))
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
}

pub fn read_json(response: ureq::Response) -> Value {
    let mut text = String::new();
    response
        .into_reader()
        .read_to_string(&mut text)
        .expect("read body");
    if text.trim().is_empty() {
        return Value::Null;
    }
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("invalid body {text:?}: {error}"))
}

fn authorized(request: ureq::Request, token: Option<&str>) -> ureq::Request {
    match token {
        Some(token) => request.set("authorization", &format!("Bearer {token}")),
        None => request,
    }
}

pub fn get(address: SocketAddr, path: &str, token: Option<&str>) -> (u16, Value) {
    let url = format!("http://{address}{path}");
    match authorized(agent().get(&url), token).call() {
        Ok(response) => (response.status(), read_json(response)),
        Err(ureq::Error::Status(status, response)) => (status, read_json(response)),
        Err(error) => panic!("GET {path} failed: {error}"),
    }
}

/// Send a request the way a person does: when the server asks for an approval,
/// approve exactly that action and send the same request once more.
fn approved(address: SocketAddr, send: impl Fn() -> (u16, Value)) -> (u16, Value) {
    let (status, body) = send();
    if body["error"]["code"].as_str() != Some("approval_required") {
        return (status, body);
    }
    approve(address, body["approval_id"].as_str().expect("approval id"));
    send()
}

pub fn post(address: SocketAddr, path: &str, body: &Value, token: Option<&str>) -> (u16, Value) {
    approved(address, || post_once(address, path, body, token))
}

/// One request with no approval, to see the server's own first answer.
pub fn post_once(
    address: SocketAddr,
    path: &str,
    body: &Value,
    token: Option<&str>,
) -> (u16, Value) {
    let url = format!("http://{address}{path}");
    match authorized(agent().post(&url), token).send_json(body.clone()) {
        Ok(response) => (response.status(), read_json(response)),
        Err(ureq::Error::Status(status, response)) => (status, read_json(response)),
        Err(error) => panic!("POST {path} failed: {error}"),
    }
}

pub fn patch(address: SocketAddr, path: &str, body: &Value, token: Option<&str>) -> (u16, Value) {
    let url = format!("http://{address}{path}");
    match authorized(agent().patch(&url), token).send_json(body.clone()) {
        Ok(response) => (response.status(), read_json(response)),
        Err(ureq::Error::Status(status, response)) => (status, read_json(response)),
        Err(error) => panic!("PATCH {path} failed: {error}"),
    }
}

pub fn delete(address: SocketAddr, path: &str, token: Option<&str>) -> (u16, Value) {
    let url = format!("http://{address}{path}");
    match authorized(agent().delete(&url), token).call() {
        Ok(response) => (response.status(), read_json(response)),
        Err(ureq::Error::Status(status, response)) => (status, read_json(response)),
        Err(error) => panic!("DELETE {path} failed: {error}"),
    }
}

/// A raw request, used to check the request body limit.
/// Open a SQLite database with a 5 s busy timeout so concurrent server or
/// daemon background writers do not cause transient `SQLITE_BUSY` flakes.
#[allow(dead_code)]
pub fn open_db(path: impl AsRef<Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}

pub fn raw_request(address: SocketAddr, request: &[u8]) -> Option<(u16, String)> {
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
