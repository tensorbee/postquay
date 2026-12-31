//! Linux-only helpers shared by the F-049 agent contract and wait tests.
//!
//! Every helper starts or talks to a disposable daemon under a fresh
//! `POSTQUAY_HOME`. No real channel, credential, IdP or agent message is used.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

#[path = "scratch.rs"]
pub mod scratch;

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    scratch::dir(format!("pq-agent-{}-{}", std::process::id(), &id[..8]))
}

pub fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.args(args).env("POSTQUAY_HOME", home);
    command
}

pub fn run(home: &Path, args: &[&str]) -> Output {
    command(home, args).output().expect("run postquay")
}

pub fn run_in(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    command(home, args)
        .current_dir(cwd)
        .output()
        .expect("run postquay")
}

pub fn run_stdin(home: &Path, cwd: &Path, args: &[&str], input: &[u8]) -> Output {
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

pub fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

/// A disposable daemon child. Dropping it kills the daemon so a failed
/// assertion never leaves a process behind.
pub struct ServiceGuard {
    child: Child,
}

impl ServiceGuard {
    pub fn new(child: Child) -> Self {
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

pub fn start(home: &Path) -> ServiceGuard {
    ServiceGuard::new(
        command(home, &["service", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service"),
    )
}

pub fn wait_ready(home: &Path) {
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

pub fn bind(home: &Path, path: &Path, channel: &str, agent: &str) -> String {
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

pub fn session_args<'a>(binding: &'a str, args: &'a [&'a str]) -> Vec<&'a str> {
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

pub fn session_run_in(home: &Path, cwd: &Path, binding: &str, args: &[&str]) -> Output {
    run_in(home, cwd, &session_args(binding, args))
}

pub fn session_run_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    run_stdin(home, cwd, &session_args(binding, args), input)
}

/// Drop-guarded session child that kills and reaps the subprocess if a test
/// unwinds before consuming it (TESTA41-001).
pub struct SessionChild(Option<Child>);

impl SessionChild {
    #[allow(dead_code)]
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }

    #[allow(dead_code)]
    pub fn into_inner(mut self) -> Child {
        self.0.take().expect("session child")
    }

    pub fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.0.take().expect("session child").wait_with_output()
    }
}

impl std::ops::Deref for SessionChild {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("session child")
    }
}

impl std::ops::DerefMut for SessionChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("session child")
    }
}

impl Drop for SessionChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take()
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Spawn one approved session running `args` and return its Drop-guarded child
/// plus the session ID that `session launch` reports on stderr before it starts
/// the child.
pub fn spawn_session(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
) -> (SessionChild, String) {
    let mut child = SessionChild(Some(
        command(home, &session_args(binding, args))
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn session"),
    ));
    let stderr = child.stderr.take().expect("session stderr");
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    reader.read_line(&mut line).expect("session info");
    let info: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|error| panic!("invalid session info {line:?}: {error}"));
    let session_id = info["session_id"].as_str().expect("session id").to_owned();
    (child, session_id)
}

pub fn wait_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("session did not exit");
        }
        sleep(Duration::from_millis(25));
    }
}

pub fn cleanup(home: &Path) {
    let _ = fs::remove_dir_all(home);
}

#[cfg(unix)]
pub fn local_operator(home: &Path, command: &str, binding: Option<&str>, input: Value) -> Value {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    let mut request = serde_json::json!({
        "version": 1, "request_id": Uuid::new_v4().to_string(), "command": command, "input": input,
    });
    if let Some(binding) = binding {
        request["binding"] = serde_json::json!(binding);
    }
    let mut socket = UnixStream::connect(home.join("service.sock")).expect("operator socket");
    socket
        .write_all(request.to_string().as_bytes())
        .expect("request");
    socket.shutdown(Shutdown::Write).expect("close write side");
    let mut response = Vec::new();
    socket.read_to_end(&mut response).expect("response");
    serde_json::from_slice(&response).expect("operator response envelope")
}
