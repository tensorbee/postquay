//! Test-only harness for spawning the real `postquay serve` binary with a
//! disposable data directory and a synthetic OIDC issuer. No real provider,
//! keyring or user data is involved.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub const WAIT: Duration = Duration::from_secs(15);
pub const CLIENT_ID: &str = "postquay-client";

pub struct OrganisationSeed<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub bootstrap_subject: &'a str,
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
    issuer: &str,
    organisations: &[OrganisationSeed<'_>],
) -> String {
    config_text_with_access_ttl(data_dir, listen, issuer, organisations, 900)
}

/// The same configuration with a short access-token lifetime, so a real-binary
/// test can observe the socket closing at expiry without an environment hook
/// (ruling R1).
pub fn config_text_with_access_ttl(
    data_dir: &Path,
    listen: &str,
    issuer: &str,
    organisations: &[OrganisationSeed<'_>],
    access_token_ttl_seconds: u64,
) -> String {
    let mut text = format!(
        "public_origin = \"https://comms.example.test\"\n\
         [server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
         [auth]\nissuer = \"{issuer}\"\nclient_id = \"{CLIENT_ID}\"\n\
         allow_loopback_issuer = true\ndevice_code = true\n\
         access_token_ttl_seconds = {access_token_ttl_seconds}\n\
         refresh_token_ttl_seconds = 2592000\n",
        data_dir.display()
    );
    for organisation in organisations {
        text.push_str(&format!(
            "[[organisations]]\nid = \"{}\"\nname = \"{}\"\n\
             bootstrap_admin_issuer = \"{issuer}\"\nbootstrap_admin_subject = \"{}\"\n",
            organisation.id, organisation.name, organisation.bootstrap_subject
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
    stderr: Option<ChildStderr>,
}

impl TestServer {
    pub fn start(config: &Path, directory: tempfile::TempDir) -> Self {
        let (child, address, readiness) = spawn_server(config);
        Self {
            stderr: None,
            child,
            address,
            directory: Some(directory),
            readiness,
        }
    }

    pub fn database(&self) -> PathBuf {
        self.directory
            .as_ref()
            .expect("server directory")
            .path()
            .join("server.sqlite3")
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
            .map(|mut pipe| {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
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
        let (child, address, readiness) = spawn_server(&config);
        self.child = child;
        self.address = address;
        self.readiness = readiness;
        self.stderr = self.child.stderr.take();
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

fn spawn_server(config: &Path) -> (Child, SocketAddr, Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["serve", "--config"])
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the server");
    let stdout = child.stdout.take().expect("server stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = reader.read_line(&mut line).expect("read readiness line");
    if read == 0 {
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
        "unexpected readiness line: {line:?}"
    );
    assert_eq!(readiness["schema_version"].as_u64(), Some(15));
    assert!(
        readiness
            .get("deletions_applied")
            .and_then(Value::as_u64)
            .is_some(),
        "the readiness line reports applied deletion records: {line:?}"
    );
    assert_eq!(
        readiness["deletions_unverified"].as_bool(),
        Some(false),
        "the readiness line reports verified deletion history: {line:?}"
    );
    let address: SocketAddr = readiness["listen"]
        .as_str()
        .expect("listen string")
        .parse()
        .expect("socket address");
    (child, address, readiness)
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

fn agent() -> ureq::Agent {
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

pub fn post(address: SocketAddr, path: &str, body: &Value, token: Option<&str>) -> (u16, Value) {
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
