//! F-051 notifications and wake receipts.
//!
//! The local acceptance tests run on Linux and macOS through the real `postquay service
//! start` binary and a synthetic launcher script; no real host is launched and
//! no model credit is spent. The remote acceptance test runs only inside a
//! disposable Secret Service against the real server binary and one-use
//! invites. Windows is deferred to F-065.

#![cfg(unix)]

#[path = "support/terminal.rs"]
mod terminal;

mod support;

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::agent::{self, ServiceGuard};
use uuid::Uuid;

struct Harness {
    home: PathBuf,
    _guard: ServiceGuard,
    infra_binding: String,
    owner_binding: String,
    infra_ws: PathBuf,
    owner_ws: PathBuf,
    launcher_dir: PathBuf,
    launcher: PathBuf,
    log: PathBuf,
}

impl Harness {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;

        let home = agent::home();
        fs::create_dir_all(&home).expect("state dir");
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("chmod");
        let guard = agent::start(&home);
        agent::wait_ready(&home);
        let created = agent::run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"],
        );
        assert!(
            created.status.success(),
            "channel create: {}",
            String::from_utf8_lossy(&created.stdout)
        );
        let infra_ws = home.join("infra-ws");
        let owner_ws = home.join("owner-ws");
        fs::create_dir_all(&infra_ws).expect("infra workspace");
        fs::create_dir_all(&owner_ws).expect("owner workspace");
        let infra_binding = agent::bind(&home, &infra_ws, "cleanroom", "infra");
        let owner_binding = agent::bind(&home, &owner_ws, "cleanroom", "owner");
        let started = agent::run(&home, &["channel", "start", "cleanroom"]);
        assert!(
            started.status.success(),
            "channel start: {}",
            String::from_utf8_lossy(&started.stdout)
        );

        let launcher_dir = home.join("launcher");
        fs::create_dir_all(&launcher_dir).expect("launcher dir");
        let launcher = launcher_dir.join("launcher.sh");
        let log = launcher_dir.join("argv.log");
        fs::write(
            &launcher,
            format!(
                "#!/bin/sh\n{{ pwd; printf '%s\\n' \"$@\"; }} >> '{}'\nexit 0\n",
                log.display()
            ),
        )
        .expect("launcher script");
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).expect("launcher mode");

        Self {
            home,
            _guard: guard,
            infra_binding,
            owner_binding,
            infra_ws,
            owner_ws,
            launcher_dir,
            launcher,
            log,
        }
    }

    fn status(&self) -> Value {
        let output = agent::run(
            &self.home,
            &["wake", "status", "--binding", &self.owner_binding, "--json"],
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "wake status failed: {value}");
        value["data"]["bindings"][0].clone()
    }

    fn configure(&self, extra: &[&str]) -> Output {
        let mut args = vec![
            "wake",
            "configure",
            "--binding",
            self.owner_binding.as_str(),
        ];
        args.extend_from_slice(extra);
        args.push("--json");
        agent::run(&self.home, &args)
    }

    fn enable(&self, extra: &[&str]) -> Value {
        let mut args = vec![
            "--enable",
            "--host",
            "codex",
            "--launcher",
            self.launcher.to_str().expect("launcher"),
            "--launcher-arg",
            "--fixed",
            "--launcher-arg",
            "two words",
            "--yes",
        ];
        args.extend_from_slice(extra);
        let output = self.configure(&args);
        let value = agent::envelope(&output);
        assert!(output.status.success(), "configure failed: {value}");
        value["data"].clone()
    }

    fn send(&self, subject: &str, body: &str) -> Value {
        self.send_with(subject, body, &[])
    }

    fn send_with(&self, subject: &str, body: &str, files: &[&str]) -> Value {
        let payload = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": "owner",
            "kind": "question",
            "subject": subject,
            "body": body,
        });
        let output = agent::session_run_stdin(
            &self.home,
            &self.infra_ws,
            &self.infra_binding,
            &[&["agent", "send", "--stdin", "--json"], files].concat(),
            payload.to_string().as_bytes(),
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "send failed: {value}");
        value["data"].clone()
    }

    fn reply(&self, parent: &str, body: &str) -> Value {
        let payload = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": parent,
            "kind": "answer",
            "body": body,
        });
        let output = agent::session_run_stdin(
            &self.home,
            &self.owner_ws,
            &self.owner_binding,
            &["agent", "reply", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "reply failed: {value}");
        value["data"].clone()
    }

    fn owner_session(&self, args: &[&str]) -> Output {
        agent::session_run_in(&self.home, &self.owner_ws, &self.owner_binding, args)
    }

    fn launches(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn wait_launches(&self, expected: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let lines = self.launches();
            if lines.len() >= expected * 3 {
                return lines;
            }
            assert!(
                Instant::now() < deadline,
                "the fixed launcher did not run: {lines:?}"
            );
            sleep(Duration::from_millis(25));
        }
    }

    fn wait_for(&self, what: &str, mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if predicate() {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            sleep(Duration::from_millis(25));
        }
    }

    fn record(&self, message_id: &str) -> Record {
        let connection = support::server::open_db(self.home.join("journal.sqlite"));
        connection
            .query_row(
                "SELECT received_at, notified_at, wake_requested_at, session_started_at,
                        claimed_at, handled_at, wake_outcome, failure_class, coalesced
                 FROM wake_records
                 WHERE binding_id = ?1 AND message_id = ?2",
                rusqlite::params![&self.owner_binding, message_id],
                |row| {
                    Ok(Record {
                        received: row.get(0)?,
                        notified: row.get(1)?,
                        requested: row.get(2)?,
                        started: row.get(3)?,
                        claimed: row.get(4)?,
                        handled: row.get(5)?,
                        outcome: row.get(6)?,
                        failure: row.get(7)?,
                        coalesced: row.get(8)?,
                    })
                },
            )
            .expect("wake record")
    }

    fn seed_pending(&self, message_id: &str) {
        let connection = support::server::open_db(self.home.join("journal.sqlite"));
        connection
            .execute(
                "INSERT INTO wake_records
                 (channel_id, message_id, agent_id, binding_id, received_at,
                  wake_requested_at, wake_outcome, coalesced, updated_at)
                 SELECT b.channel_id, ?1, b.agent_id, b.binding_id,
                        strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                        strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'launched', 0,
                        strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 FROM bindings b WHERE b.binding_id = ?2",
                rusqlite::params![message_id, &self.owner_binding],
            )
            .expect("seed pending wake");
    }
}

// Two fields are only read by the test with a server, on Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
struct Record {
    received: Option<String>,
    notified: Option<String>,
    requested: Option<String>,
    started: Option<String>,
    claimed: Option<String>,
    handled: Option<String>,
    outcome: Option<String>,
    failure: Option<String>,
    coalesced: i64,
}

/// One long-running synthetic session started by the test. Dropping it writes
/// its stop file, waits for a clean exit and kills it only as a last resort, so
/// a failed assertion never leaves a child behind.
struct PollingSession {
    child: Child,
    stop: PathBuf,
}

impl PollingSession {
    fn stop(&mut self) {
        let _ = fs::write(&self.stop, b"stop");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if self
                .child
                .try_wait()
                .map(|status| status.is_some())
                .unwrap_or(false)
            {
                return;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for PollingSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start `postquay session launch --binding BINDING -- PROGRAM` and return the
/// Drop-guarded child plus the session ID printed on stderr.
fn spawn_program_session(
    home: &Path,
    cwd: &Path,
    binding: &str,
    program: &Path,
) -> (agent::SessionChild, String) {
    let mut child = agent::SessionChild::new(
        agent::command(
            home,
            &[
                "session",
                "launch",
                "--binding",
                binding,
                "--",
                program.to_str().expect("program"),
            ],
        )
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn session"),
    );
    let stderr = child.stderr.take().expect("session stderr");
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    reader.read_line(&mut line).expect("session info");
    let info: Value = serde_json::from_str(line.trim()).expect("session info json");
    let session_id = info["session_id"].as_str().expect("session id").to_owned();
    (child, session_id)
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Ask the service to stop cleanly before `ServiceGuard::drop` sends
        // SIGKILL so the wake supervisor terminates any in-flight launcher
        // process groups (e.g. `sleep 300`) instead of leaking them on panic
        // (TESTB40-001).
        if self._guard.try_wait().ok().flatten().is_none() {
            let _ = agent::run(&self.home, &["service", "stop"]);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if self._guard.try_wait().ok().flatten().is_some() {
                    break;
                }
                sleep(Duration::from_millis(25));
            }
            if self._guard.try_wait().ok().flatten().is_none() {
                let _ = self._guard.kill();
                let _ = self._guard.wait();
            }
        }
        agent::cleanup(&self.home);
    }
}

/// Wait for a synthetic launcher to write its own PID and its child's PID.
fn wait_pids(pid_file: &Path, child_file: &Path) -> (i32, i32) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let pid = fs::read_to_string(pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        let child = fs::read_to_string(child_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        if let (Some(pid), Some(child)) = (pid, child) {
            return (pid, child);
        }
        assert!(
            Instant::now() < deadline,
            "the in-flight launcher never wrote its PIDs"
        );
        sleep(Duration::from_millis(25));
    }
}

/// True while the process exists and is not a zombie. A cancelled process group
/// may leave a zombie that init has not reaped yet; that is not a running child.
fn process_running(pid: i32) -> bool {
    use std::process::Command;
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output();
    #[cfg(target_os = "linux")]
    let output = output.or_else(|_| {
        // A small image may have no `ps`.
        Command::new("sed")
            .args(["s/.*) //", &format!("/proc/{pid}/stat")])
            .output()
    });
    let state = output.expect("ask for the process").stdout;
    let state = String::from_utf8_lossy(&state).trim().to_owned();
    !state.is_empty() && !state.starts_with('Z')
}

/// The cancellation must stop the launcher and its forked child within a few
/// seconds, not at `max_runtime`.
fn wait_processes_gone(pid: i32, child: i32) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if !process_running(pid) && !process_running(child) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "a cancelled launcher or its forked child is still running"
        );
        sleep(Duration::from_millis(25));
    }
}

#[test]
fn local_notification_is_the_default_and_the_fixed_launcher_never_sees_message_text() {
    let harness = Harness::new();

    // The local-notification default: no settings row, no launcher.
    let status = harness.status();
    assert_eq!(status["configured"].as_bool(), Some(false));
    assert_eq!(status["enabled"].as_bool(), Some(false));
    assert_eq!(status["mode"].as_str(), Some("local"));
    assert_eq!(status["counts"]["received"].as_i64(), Some(0));
    assert_eq!(status["counts"]["notified"].as_i64(), Some(0));
    assert_eq!(status["awaiting_session"].as_bool(), Some(false));

    // Enabling without --yes on a non-TTY is a refusal that writes nothing.
    let unconfirmed = harness.configure(&[
        "--enable",
        "--host",
        "codex",
        "--launcher",
        harness.launcher.to_str().expect("launcher"),
    ]);
    assert_eq!(unconfirmed.status.code(), Some(2));
    assert_eq!(
        agent::envelope(&unconfirmed)["error"]["code"].as_str(),
        Some("confirmation_required")
    );
    // A program that asked for JSON is not asked at a terminal either.
    let mut command = agent::command(
        &harness.home,
        &[
            "wake",
            "configure",
            "--binding",
            &harness.owner_binding,
            "--enable",
            "--host",
            "codex",
            "--launcher",
            harness.launcher.to_str().expect("launcher"),
            "--json",
        ],
    );
    let answer = terminal::at_a_terminal(&mut command);
    assert_eq!(
        agent::envelope(&answer)["error"]["code"].as_str(),
        Some("confirmation_required")
    );
    // Nor does anybody who is there, about something that cannot be done.
    let mut command = agent::command(
        &harness.home,
        &[
            "wake",
            "configure",
            "--binding",
            &harness.owner_binding,
            "--enable",
            "--host",
            "no-such-host",
            "--launcher",
            harness.launcher.to_str().expect("launcher"),
        ],
    );
    let answer = terminal::at_a_terminal(&mut command);
    let asked = String::from_utf8_lossy(&answer.stderr);
    assert!(!answer.status.success());
    assert!(!asked.contains("[y/N]"), "{asked}");
    assert_eq!(harness.status()["enabled"].as_bool(), Some(false));

    let malicious = "line one\n$(touch PWNED)\n`touch PWNED2`\n";
    let first = harness.send("Synthetic wake", malicious);
    let first_message = first["message_id"].as_str().expect("message id").to_owned();
    let record = harness.record(&first_message);
    assert!(
        record.received.is_some(),
        "received commits with the message"
    );
    assert!(
        record.notified.is_some(),
        "a running channel records the local notification"
    );
    assert!(
        record.requested.is_none(),
        "the local default requests no host wake"
    );
    assert!(harness.launches().is_empty(), "no launcher without opt-in");
    assert_eq!(harness.status()["counts"]["received"].as_i64(), Some(1));
    assert_eq!(harness.status()["counts"]["notified"].as_i64(), Some(1));

    // A message with a file arrives like any other.
    fs::write(harness.infra_ws.join("Report.txt"), b"report").expect("file");
    let filed = harness.send_with("With a file", "see it", &["--attach", "Report.txt"]);
    let filed = harness.record(filed["message_id"].as_str().expect("message id"));
    assert!(filed.received.is_some() && filed.notified.is_some());

    let configured = harness.enable(&[]);
    assert_eq!(configured["configured"].as_bool(), Some(true));
    assert_eq!(configured["enabled"].as_bool(), Some(true));
    assert_eq!(configured["mode"].as_str(), Some("host"));
    assert_eq!(
        configured["verified"].as_bool(),
        Some(false),
        "nothing is verified before a real wake-to-session chain"
    );

    let second = harness.send("Synthetic wake two", malicious);
    let second_message = second["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    let lines = harness.wait_launches(1);
    assert_eq!(
        lines.len(),
        3,
        "one launch and its fixed arguments: {lines:?}"
    );
    let root = fs::canonicalize(&harness.owner_ws).expect("canonical owner root");
    assert_eq!(
        lines[0],
        root.to_str().expect("root"),
        "the launcher runs with the binding root as cwd"
    );
    assert_eq!(lines[1], "--fixed");
    assert_eq!(lines[2], "two words");
    for line in &lines {
        assert!(
            !line.contains("Synthetic") && !line.contains("PWNED") && !line.contains("touch"),
            "no message text reaches the launcher: {line:?}"
        );
    }
    assert!(!harness.owner_ws.join("PWNED").exists());
    assert!(!harness.owner_ws.join("PWNED2").exists());
    assert!(!harness.launcher_dir.join("PWNED").exists());

    let status = harness.status();
    assert_eq!(status["awaiting_session"].as_bool(), Some(true));
    assert_eq!(status["counts"]["wake_requested"].as_i64(), Some(1));
    assert_eq!(status["counts"]["session_started"].as_i64(), Some(0));
    assert_eq!(status["counts"]["handled"].as_i64(), Some(0));
    assert_eq!(
        status["verified"].as_bool(),
        Some(false),
        "a sleeping host is never shown as verified or handled"
    );

    // A real session for that binding writes `session started` and verifies
    // the recorded wake-to-session chain (S9-R3).
    let inbox = harness.owner_session(&["agent", "inbox", "--json"]);
    assert!(
        inbox.status.success(),
        "session inbox failed: {}",
        String::from_utf8_lossy(&inbox.stdout)
    );
    let status = harness.status();
    assert_eq!(status["counts"]["session_started"].as_i64(), Some(1));
    assert_eq!(status["awaiting_session"].as_bool(), Some(false));
    assert_eq!(status["verified"].as_bool(), Some(true));

    // A local reply records `handled`; a local channel has no claims.
    harness.reply(&second_message, "Synthetic answer.");
    let status = harness.status();
    assert_eq!(status["counts"]["handled"].as_i64(), Some(1));
    assert_eq!(status["counts"]["claimed"].as_i64(), Some(0));
    let claim = agent::session_run_stdin(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &["agent", "claim", &second_message, "--json"],
        json!({"operation_id": Uuid::new_v4().to_string()})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(claim.status.code(), Some(2));
    assert_eq!(
        agent::envelope(&claim)["error"]["code"].as_str(),
        Some("unsupported")
    );

    // The status read is content-free and refused inside an approved session.
    let output = agent::run(
        &harness.home,
        &[
            "wake",
            "status",
            "--binding",
            &harness.owner_binding,
            "--json",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for forbidden in ["Synthetic", "PWNED", "cleanroom", "infra", "owner"] {
        assert!(
            !stdout.contains(forbidden),
            "wake status must not carry {forbidden:?}: {stdout}"
        );
    }
    let inside = harness.owner_session(&[
        "wake",
        "status",
        "--binding",
        &harness.owner_binding,
        "--json",
    ]);
    assert_eq!(inside.status.code(), Some(5));
    assert_eq!(
        agent::envelope(&inside)["error"]["code"].as_str(),
        Some("operator_forbidden")
    );
}

#[test]
fn coalescing_and_the_rate_limit_are_enforced_before_a_launch() {
    let harness = Harness::new();
    harness.enable(&["--coalesce", "10", "--rate-limit", "1"]);

    let first = harness.send("Synthetic coalesce one", "Synthetic body one.");
    let first_message = first["message_id"].as_str().expect("message id").to_owned();
    harness.wait_launches(1);

    let second = harness.send("Synthetic coalesce two", "Synthetic body two.");
    let second_message = second["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    sleep(Duration::from_millis(250));
    assert_eq!(
        harness.launches().len(),
        3,
        "a message inside the coalesce window launches nothing"
    );
    let pending = harness.record(&first_message);
    assert_eq!(pending.coalesced, 1, "the coalesced counter increments");
    assert!(
        harness.record(&second_message).requested.is_none(),
        "the coalesced item is not itself requested"
    );

    // Wait past the coalesce window; the hourly limit then refuses the next
    // wake and records a content-free failure.
    sleep(Duration::from_secs(11));
    let third = harness.send("Synthetic rate limit", "Synthetic body three.");
    let third_message = third["message_id"].as_str().expect("message id").to_owned();
    harness.wait_for("a rate-limited record", || {
        harness.record(&third_message).outcome.as_deref() == Some("rate_limited")
    });
    assert_eq!(
        harness.record(&third_message).failure.as_deref(),
        Some("rate_limited")
    );
    assert_eq!(harness.launches().len(), 3, "no launch after the limit");
    let status = harness.status();
    assert_eq!(status["counts"]["wake_requested"].as_i64(), Some(1));
    let failures = status["failures"].as_array().expect("failures");
    assert!(
        failures
            .iter()
            .any(|failure| failure["failure_class"].as_str() == Some("rate_limited")),
        "the failure log is bounded and content-free: {failures:?}"
    );
}

#[test]
fn stop_revoke_and_disable_cancel_pending_wakes_and_prevent_a_launch() {
    use std::os::unix::fs::PermissionsExt;

    let harness = Harness::new();
    harness.enable(&["--coalesce", "10", "--rate-limit", "1"]);

    // A session authenticates first and stays open, so the wake requested
    // afterwards stays pending until the session is revoked. An `agent wait`
    // session would return as soon as the message arrives, and with the program
    // its session ends.
    let stop = harness.home.join("revoke-session.stop");
    let script = harness.home.join("revoke-session.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nwhile [ ! -f '{stop}' ]; do sleep 0.1; done\n",
            stop = stop.display()
        ),
    )
    .expect("session script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("script mode");
    let (child, session_id) = spawn_program_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &script,
    );
    let mut session = PollingSession {
        child: child.into_inner(),
        stop: stop.clone(),
    };
    sleep(Duration::from_millis(300));
    let first = harness.send("Synthetic revoke", "Synthetic body.");
    let first_message = first["message_id"].as_str().expect("message id").to_owned();
    harness.wait_launches(1);
    let second = harness.send("Synthetic coalesced", "Synthetic body.");
    let second_message = second["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    sleep(Duration::from_millis(250));
    assert_eq!(harness.launches().len(), 3);
    assert_eq!(harness.record(&first_message).coalesced, 1);

    let revoked = agent::run(&harness.home, &["session", "revoke", &session_id]);
    assert!(
        revoked.status.success(),
        "session revoke failed: {}",
        String::from_utf8_lossy(&revoked.stdout)
    );
    let record = harness.record(&first_message);
    assert_eq!(record.outcome.as_deref(), Some("cancelled"));
    assert_eq!(record.failure.as_deref(), Some("session_revoked"));
    assert_eq!(harness.launches().len(), 3, "revocation launches nothing");
    session.stop();

    // A stop cancels every pending record of the channel in its short
    // transaction. The second message coalesced into the first record.
    let pending = Uuid::new_v4().to_string();
    harness.seed_pending(&pending);
    let stopped = agent::run(&harness.home, &["channel", "stop", "cleanroom"]);
    assert!(
        stopped.status.success(),
        "channel stop failed: {}",
        String::from_utf8_lossy(&stopped.stdout)
    );
    let record = harness.record(&pending);
    assert_eq!(record.outcome.as_deref(), Some("cancelled"));
    assert_eq!(record.failure.as_deref(), Some("channel_stopped"));
    assert!(
        record.started.is_none(),
        "cancellation never invents a session stage"
    );

    // Restart and prove `wake configure --disable` cancels and stops launching.
    assert!(
        agent::run(&harness.home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );
    let third = harness.send("Synthetic disable", "Synthetic body.");
    let third_message = third["message_id"].as_str().expect("message id").to_owned();
    harness.wait_launches(2);
    assert_eq!(harness.launches().len(), 6);
    let disabled = harness.configure(&["--disable"]);
    let disabled_value = agent::envelope(&disabled);
    assert!(
        disabled.status.success(),
        "disable failed: {disabled_value}"
    );
    assert_eq!(disabled_value["data"]["enabled"].as_bool(), Some(false));
    let record = harness.record(&third_message);
    assert_eq!(record.outcome.as_deref(), Some("cancelled"));
    assert_eq!(record.failure.as_deref(), Some("binding_disabled"));

    let fourth = harness.send("Synthetic local", "Synthetic body.");
    let fourth_message = fourth["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    sleep(Duration::from_millis(500));
    assert_eq!(
        harness.launches().len(),
        6,
        "a disabled binding launches nothing"
    );
    let record = harness.record(&fourth_message);
    assert!(record.received.is_some());
    assert!(record.notified.is_some());
    assert!(record.requested.is_none());
    assert!(
        harness.record(&second_message).requested.is_none(),
        "the coalesced item was never requested"
    );
}

/// A cancellation kills a launcher already handed to the supervisor: the fixed
/// program and the child it forks are gone within a few seconds, not at
/// `max_runtime`, and the record stays `cancelled` with its reason.
#[test]
fn a_channel_stop_and_a_session_revoke_kill_an_in_flight_launcher() {
    use std::os::unix::fs::PermissionsExt;

    let harness = Harness::new();
    let pid_file = harness.launcher_dir.join("launcher.pid");
    let child_file = harness.launcher_dir.join("child.pid");
    let launcher = harness.launcher_dir.join("in-flight.sh");
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\necho $$ > '{pid}'\nsleep 300 &\necho $! > '{child}'\nwait\n",
            pid = pid_file.display(),
            child = child_file.display()
        ),
    )
    .expect("launcher script");
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).expect("launcher mode");
    let configured = harness.configure(&[
        "--enable",
        "--host",
        "codex",
        "--launcher",
        launcher.to_str().expect("launcher"),
        "--max-runtime",
        "3600",
        "--rate-limit",
        "60",
        "--coalesce",
        "10",
        "--yes",
    ]);
    let configured_value = agent::envelope(&configured);
    assert!(
        configured.status.success(),
        "configure failed: {configured_value}"
    );

    // A channel stop kills the launcher and its process group.
    let sent = harness.send("Synthetic in flight", "Synthetic body.");
    let stopped_message = sent["message_id"].as_str().expect("message id").to_owned();
    let (pid, child) = wait_pids(&pid_file, &child_file);
    assert!(process_running(pid), "the launcher is in flight");
    assert!(process_running(child), "the forked child is in flight");
    let stopped = agent::run(&harness.home, &["channel", "stop", "cleanroom"]);
    assert!(
        stopped.status.success(),
        "channel stop failed: {}",
        String::from_utf8_lossy(&stopped.stdout)
    );
    wait_processes_gone(pid, child);
    let record = harness.record(&stopped_message);
    assert_eq!(record.outcome.as_deref(), Some("cancelled"));
    assert_eq!(record.failure.as_deref(), Some("channel_stopped"));
    // A late supervisor report must not turn `cancelled` back into `launched`.
    sleep(Duration::from_millis(250));
    assert_eq!(
        harness.record(&stopped_message).outcome.as_deref(),
        Some("cancelled")
    );

    // A session revoke kills a launcher already in flight for that binding.
    assert!(
        agent::run(&harness.home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );
    let stop = harness.home.join("in-flight-session.stop");
    let script = harness.home.join("in-flight-session.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nwhile [ ! -f '{stop}' ]; do sleep 0.1; done\n",
            stop = stop.display()
        ),
    )
    .expect("session script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("script mode");
    let (child_process, session_id) = spawn_program_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &script,
    );
    let mut session = PollingSession {
        child: child_process.into_inner(),
        stop: stop.clone(),
    };
    sleep(Duration::from_millis(300));
    let _ = fs::remove_file(&pid_file);
    let _ = fs::remove_file(&child_file);
    let sent = harness.send("Synthetic revoked in flight", "Synthetic body.");
    let revoked_message = sent["message_id"].as_str().expect("message id").to_owned();
    let (pid, child) = wait_pids(&pid_file, &child_file);
    assert!(process_running(pid), "the launcher is in flight");

    // Another session of this folder that only ends leaves it alone.
    let (mut other, _) = spawn_program_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        Path::new("/bin/ls"),
    );
    assert!(other.wait().expect("other session").success());
    sleep(Duration::from_millis(250));
    assert!(process_running(pid), "the launcher goes on");
    assert_eq!(
        harness.record(&revoked_message).outcome.as_deref(),
        Some("launched")
    );
    let revoked = agent::run(&harness.home, &["session", "revoke", &session_id]);
    assert!(
        revoked.status.success(),
        "session revoke failed: {}",
        String::from_utf8_lossy(&revoked.stdout)
    );
    wait_processes_gone(pid, child);
    let record = harness.record(&revoked_message);
    assert_eq!(record.outcome.as_deref(), Some("cancelled"));
    assert_eq!(record.failure.as_deref(), Some("session_revoked"));
    session.stop();
}

#[test]
fn a_session_started_before_the_wake_never_marks_or_verifies_it() {
    use std::os::unix::fs::PermissionsExt;

    let harness = Harness::new();
    harness.enable(&["--coalesce", "10", "--rate-limit", "6"]);

    // A manual session is approved before the wake and keeps polling `inbox`.
    let stop = harness.home.join("poll.stop");
    let answered = harness.home.join("poll.answered");
    let script = harness.home.join("poll.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nwhile [ ! -f '{stop}' ]; do\n  '{pq}' agent inbox --json >/dev/null 2>&1 && echo ok >> '{answered}'\n  sleep 0.1\ndone\n",
            stop = stop.display(),
            answered = answered.display(),
            pq = env!("CARGO_BIN_EXE_postquay"),
        ),
    )
    .expect("polling script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("script mode");
    let (child, session_id) = spawn_program_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &script,
    );
    let mut polling = PollingSession {
        child: child.into_inner(),
        stop: stop.clone(),
    };
    assert!(!session_id.is_empty());
    sleep(Duration::from_millis(300));

    let sent = harness.send("Synthetic pre-existing session", "Synthetic body.");
    let message = sent["message_id"].as_str().expect("message id").to_owned();
    harness.wait_launches(1);
    harness.wait_for("a recorded wake request", || {
        harness.record(&message).requested.is_some()
    });
    // The session keeps calling inbox after the request, but it was issued
    // before the wake, so it can neither mark nor verify it (S9-R3).
    let calls = || fs::read_to_string(&answered).map_or(0, |text| text.lines().count());
    let before = calls();
    harness.wait_for("two more answered calls", || calls() >= before + 2);
    let record = harness.record(&message);
    assert!(
        record.started.is_none(),
        "a session issued before the wake never marks a later wake"
    );
    let status = harness.status();
    assert_eq!(
        status["counts"]["session_started"].as_i64(),
        Some(0),
        "a pre-existing session is not a wake-to-session chain"
    );
    assert_eq!(status["awaiting_session"].as_bool(), Some(true));
    assert_eq!(status["verified"].as_bool(), Some(false));

    // A session issued after the wake is the real wake-to-session chain.
    let inbox = harness.owner_session(&["agent", "inbox", "--json"]);
    assert!(
        inbox.status.success(),
        "session inbox failed: {}",
        String::from_utf8_lossy(&inbox.stdout)
    );
    let status = harness.status();
    assert_eq!(status["counts"]["session_started"].as_i64(), Some(1));
    assert_eq!(status["verified"].as_bool(), Some(true));
    assert_eq!(status["awaiting_session"].as_bool(), Some(false));

    // Stop the session this test started; no child outlives the test.
    polling.stop();
}

#[test]
fn a_session_launched_by_the_fixed_launcher_verifies_the_wake() {
    use std::os::unix::fs::PermissionsExt;

    let harness = Harness::new();
    // The synthetic launcher runs the real binary as a session for the same
    // binding: exactly what an operator-configured host wrapper would do, with
    // no message-derived argument.
    let launcher = harness.launcher_dir.join("session-launcher.sh");
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec '{pq}' session launch --binding '{binding}' -- '{pq}' agent inbox --json\n",
            pq = env!("CARGO_BIN_EXE_postquay"),
            binding = harness.owner_binding,
        ),
    )
    .expect("launcher script");
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).expect("launcher mode");
    let configured = harness.configure(&[
        "--enable",
        "--host",
        "codex",
        "--launcher",
        launcher.to_str().expect("launcher"),
        "--yes",
    ]);
    let configured_value = agent::envelope(&configured);
    assert!(
        configured.status.success(),
        "configure failed: {configured_value}"
    );
    assert_eq!(configured_value["data"]["verified"].as_bool(), Some(false));

    let sent = harness.send("Synthetic launcher session", "Synthetic body.");
    let message = sent["message_id"].as_str().expect("message id").to_owned();
    harness.wait_for("the launcher's session to verify the wake", || {
        harness.status()["verified"].as_bool() == Some(true)
    });
    let record = harness.record(&message);
    assert!(record.requested.is_some());
    assert!(
        record.started.is_some(),
        "the session issued by the launcher marks the wake"
    );
    let status = harness.status();
    assert_eq!(status["counts"]["session_started"].as_i64(), Some(1));
    assert_eq!(status["awaiting_session"].as_bool(), Some(false));
}

/// The agent has read its inbox and works on. Another one beside it would
/// change the same files, and a stop has to reach it.
#[test]
fn an_agent_at_work_is_neither_doubled_nor_forgotten() {
    use std::os::unix::fs::PermissionsExt;

    let harness = Harness::new();
    let log = harness.launcher_dir.join("agents");
    let agent = harness.launcher_dir.join("agent.sh");
    let launcher = harness.launcher_dir.join("at-work.sh");
    let pq = env!("CARGO_BIN_EXE_postquay");
    for (path, text) in [
        (
            &agent,
            format!(
                "#!/bin/sh\n'{pq}' agent inbox --json > /dev/null\necho $$ >> '{}'\nsleep 300\n",
                log.display()
            ),
        ),
        (
            &launcher,
            format!(
                "#!/bin/sh\nexec '{pq}' session launch --binding '{}' -- '{}'\n",
                harness.owner_binding,
                agent.display()
            ),
        ),
    ] {
        fs::write(path, text).expect("script");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("script mode");
    }
    let configured = harness.configure(&[
        "--enable",
        "--host",
        "codex",
        "--launcher",
        launcher.to_str().expect("launcher"),
        "--max-runtime",
        "3600",
        "--yes",
    ]);
    assert!(configured.status.success(), "{configured:?}");
    let agents = || -> Vec<i32> {
        let text = fs::read_to_string(&log).unwrap_or_default();
        text.lines().filter_map(|line| line.parse().ok()).collect()
    };
    harness.send("Synthetic first", "Synthetic body.");
    harness.wait_for("the agent to read its inbox", || agents().len() == 1);
    let second = harness.send("Synthetic second", "Synthetic body.");
    let second = second["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    harness.wait_for("the second request", || {
        harness.record(&second).requested.is_some()
    });
    sleep(Duration::from_secs(1));
    let running = agents();
    assert_eq!(running.len(), 1, "the second waits for the first");
    assert!(process_running(running[0]));
    let stopped = agent::run(&harness.home, &["channel", "stop", "cleanroom"]);
    assert!(stopped.status.success(), "{stopped:?}");
    wait_processes_gone(running[0], running[0]);
    sleep(Duration::from_millis(250));
    assert_eq!(agents().len(), 1, "and is cancelled with it");
}

/// The remote acceptance demonstration: a real claim report writes `claimed`
/// and verifies the binding, a reply writes `handled`, and a pending wake is
/// cancelled by a channel stop. It runs only in a disposable Secret Service.
#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use rusqlite::OptionalExtension;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use support::server::{
        TestServer, get, invite, invite_link, post, private_tempdir, wait_until_ready,
    };

    const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_WAKE";
    const ORG: &str = "66666666-6666-4666-8666-666666666666";
    const TEST_NAME: &str = "acceptance::remote_claim_reply_and_stop_write_honest_stages";

    fn tools_available() -> bool {
        let dbus = std::process::Command::new("dbus-run-session")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        let keyring = std::process::Command::new("gnome-keyring-daemon")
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
        let status = std::process::Command::new("dbus-run-session")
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
            "the disposable Secret Service wake flow failed"
        );
        false
    }

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).expect("create directory");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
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

    fn start_keyring() {
        let mut keyring = std::process::Command::new("gnome-keyring-daemon")
            .args(["--unlock", "--components=secrets"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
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

    fn admin_token(server: &TestServer) -> String {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, "synthetic-subject", ORG),
                "device": {"hostname_label": "synthetic-admin", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "admin exchange failed: {body}");
        body["access_token"]
            .as_str()
            .expect("admin token")
            .to_owned()
    }

    fn exchange(server: &TestServer) -> Value {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, "subject-b", ORG),
                "device": {"hostname_label": "host-b", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "exchange failed: {body}");
        body
    }

    fn add_member(server: &TestServer, admin: &str) {
        let (status, body) = post(
            server.address,
            "/v1/admin/members",
            &json!({
                "role": "member",
                "kind": "human",
                "name": "subject-b",
            }),
            Some(admin),
        );
        assert_eq!(status, 201, "add member failed: {body}");
    }

    fn invite_and_redeem(
        server: &TestServer,
        admin: &str,
        b_token: &str,
        b_account: &str,
        channel_id: &str,
    ) -> String {
        let (status, invitation) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/invitations"),
            &json!({"intended_account_id": b_account, "agent_name": "builder"}),
            Some(admin),
        );
        assert_eq!(status, 201, "invitation failed: {invitation}");
        let invite = invitation["invite"].as_str().expect("invite");
        let rest = invite.strip_prefix("postquay://").expect("invite scheme");
        let (_origin, rest) = rest.split_once("/join/").expect("join path");
        let (invite_id, secret) = rest.split_once('#').expect("invite id and secret");
        let (status, redeemed) = post(
            server.address,
            "/v1/invitations/redeem",
            &json!({"invite_id": invite_id, "secret": secret}),
            Some(b_token),
        );
        assert_eq!(status, 200, "redeem failed: {redeemed}");
        redeemed["agent_id"].as_str().expect("b agent").to_owned()
    }

    fn create_session(
        server: &TestServer,
        token: &str,
        channel_id: &str,
        agent_id: &str,
    ) -> String {
        let (status, session) = post(
            server.address,
            "/v1/sessions",
            &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
            Some(token),
        );
        assert_eq!(status, 201, "session failed: {session}");
        session["session_id"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    fn generation(server: &TestServer, token: &str, channel_id: &str) -> i64 {
        let (status, detail) = get(
            server.address,
            &format!("/v1/channels/{channel_id}"),
            Some(token),
        );
        assert_eq!(status, 200, "channel detail failed: {detail}");
        detail["generation"].as_i64().expect("generation")
    }

    fn publish(
        server: &TestServer,
        token: &str,
        channel_id: &str,
        session_id: &str,
        generation: i64,
    ) -> String {
        let message_id = Uuid::new_v4().to_string();
        let (status, published) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/messages"),
            &json!({
                "message_id": message_id,
                "operation_id": Uuid::new_v4().to_string(),
                "generation": generation,
                "session_id": session_id,
                "kind": "question",
                "recipient": "infra",
                "subject": "Synthetic wake",
                "body": "Synthetic wake exercise.",
            }),
            Some(token),
        );
        assert_eq!(status, 201, "publish failed: {published}");
        message_id
    }

    fn wait_until(limit: Duration, what: &str, mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + limit;
        loop {
            if predicate() {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            sleep(Duration::from_millis(25));
        }
    }

    fn wake_row(home: &Path, binding: &str, message_id: &str) -> Record {
        wake_row_opt(home, binding, message_id).expect("wake record")
    }

    fn wake_row_opt(home: &Path, binding: &str, message_id: &str) -> Option<Record> {
        let connection = support::server::open_db(home.join("journal.sqlite"));
        connection
            .query_row(
                "SELECT received_at, notified_at, wake_requested_at, session_started_at,
                        claimed_at, handled_at, wake_outcome, failure_class, coalesced
                 FROM wake_records
                 WHERE binding_id = ?1 AND message_id = ?2",
                rusqlite::params![binding, message_id],
                |row| {
                    Ok(Record {
                        received: row.get(0)?,
                        notified: row.get(1)?,
                        requested: row.get(2)?,
                        started: row.get(3)?,
                        claimed: row.get(4)?,
                        handled: row.get(5)?,
                        outcome: row.get(6)?,
                        failure: row.get(7)?,
                        coalesced: row.get(8)?,
                    })
                },
            )
            .optional()
            .expect("wake record")
    }

    fn verified(home: &Path, binding: &str) -> bool {
        let connection = support::server::open_db(home.join("journal.sqlite"));
        connection
            .query_row(
                "SELECT verified_at IS NOT NULL FROM wake_settings WHERE binding_id = ?1",
                rusqlite::params![binding],
                |row| row.get(0),
            )
            .expect("verified flag")
    }

    #[test]
    fn remote_claim_reply_and_stop_write_honest_stages() {
        if !enter_disposable() {
            return;
        }
        start_keyring();
        let server_dir = private_tempdir();
        let config = write_config(server_dir.path(), "127.0.0.1:0");
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let origin = server.pin_origin(&config);

        let state = private_tempdir();
        let guard = agent::start(state.path());
        agent::wait_ready(state.path());
        let login = agent::run(
            state.path(),
            &[
                "connect",
                &invite_link(&origin, "synthetic-subject"),
                "--profile",
                "eng",
                "--yes",
                "--json",
            ],
        );
        let login_value = agent::envelope(&login);
        assert!(
            login.status.success(),
            "login failed: {login_value} stderr={}",
            String::from_utf8_lossy(&login.stderr)
        );
        let channel = agent::run(
            state.path(),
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
        let channel_value = agent::envelope(&channel);
        assert!(
            channel.status.success(),
            "channel create failed: {channel_value}"
        );
        let remote_channel_id = channel_value["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();

        // The binding exists before the page arrives so the ingest transaction
        // records `received` and `notified`.
        let workspace = private_tempdir();
        let binding = agent::bind(state.path(), workspace.path(), "remote", "infra");

        let admin = admin_token(&server);
        add_member(&server, &admin);
        let b = exchange(&server);
        let b_token = b["access_token"].as_str().expect("b token").to_owned();
        let b_account = b["account"]["account_id"]
            .as_str()
            .expect("b account")
            .to_owned();
        let b_agent = invite_and_redeem(&server, &admin, &b_token, &b_account, &remote_channel_id);
        let generation = generation(&server, &b_token, &remote_channel_id);
        let b_session = create_session(&server, &b_token, &remote_channel_id, &b_agent);
        let first_message = publish(
            &server,
            &b_token,
            &remote_channel_id,
            &b_session,
            generation,
        );

        assert!(
            agent::run(
                state.path(),
                &["channel", "start", "remote", "--profile", "eng"]
            )
            .status
            .success()
        );
        wait_until(Duration::from_secs(45), "the first inbox row", || {
            wake_row_opt(state.path(), &binding, &first_message)
                .is_some_and(|row| row.received.is_some())
        });
        let row = wake_row(state.path(), &binding, &first_message);
        assert!(row.notified.is_some(), "a running channel notifies locally");
        assert!(row.requested.is_none(), "the default requests no wake");

        // Enable the fixed launcher and publish a second message.
        let launcher_dir = state.path().join("launcher");
        fs::create_dir_all(&launcher_dir).expect("launcher dir");
        let launcher = launcher_dir.join("launcher.sh");
        fs::write(&launcher, "#!/bin/sh\nexit 0\n").expect("launcher script");
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).expect("launcher mode");
        let configured = agent::run(
            state.path(),
            &[
                "wake",
                "configure",
                "--binding",
                &binding,
                "--enable",
                "--host",
                "codex",
                "--launcher",
                launcher.to_str().expect("launcher"),
                "--yes",
                "--json",
            ],
        );
        assert!(
            configured.status.success(),
            "configure failed: {}",
            String::from_utf8_lossy(&configured.stdout)
        );

        // A claim made after a failed wake writes `claimed` but never verifies
        // the binding (S9-R3, finding 2). Removing the fixed launcher makes the
        // wake request record `failed`/`launch_failed` synchronously, with no
        // supervisor report to race the seeded row; the claim is a real report
        // against the disposable server.
        fs::remove_file(&launcher).expect("remove launcher");
        let failed_message = publish(
            &server,
            &b_token,
            &remote_channel_id,
            &b_session,
            generation,
        );
        assert!(
            agent::run(
                state.path(),
                &["channel", "start", "remote", "--profile", "eng"]
            )
            .status
            .success()
        );
        wait_until(Duration::from_secs(45), "the failed-wake row", || {
            wake_row_opt(state.path(), &binding, &failed_message).is_some_and(|row| {
                row.received.is_some() && row.outcome.as_deref() == Some("failed")
            })
        });
        {
            let connection = support::server::open_db(state.path().join("journal.sqlite"));
            connection
                .execute(
                    "UPDATE wake_records
                     SET wake_requested_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE binding_id = ?1 AND message_id = ?2",
                    rusqlite::params![&binding, &failed_message],
                )
                .expect("seed failed wake request");
        }
        let failed_claim = agent::session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "claim", &failed_message, "--json"],
            json!({"operation_id": Uuid::new_v4().to_string()})
                .to_string()
                .as_bytes(),
        );
        let failed_claim_value = agent::envelope(&failed_claim);
        assert!(
            failed_claim.status.success(),
            "claim after a failed wake failed: {failed_claim_value} stderr={}",
            String::from_utf8_lossy(&failed_claim.stderr)
        );
        let row = wake_row(state.path(), &binding, &failed_message);
        assert!(
            row.claimed.is_some(),
            "a claim after a failed wake is still a recorded stage"
        );
        assert!(
            !verified(state.path(), &binding),
            "a claim after a failed wake never verifies"
        );
        fs::write(&launcher, "#!/bin/sh\nexit 0\n").expect("restore launcher script");
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))
            .expect("restore launcher mode");

        let second_message = publish(
            &server,
            &b_token,
            &remote_channel_id,
            &b_session,
            generation,
        );
        // An explicit start submits one catch-up fetch, so the test never
        // depends on a hint socket being subscribed before the publish.
        let started = agent::run(
            state.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        assert!(
            started.status.success(),
            "channel start failed: {}",
            String::from_utf8_lossy(&started.stdout)
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if wake_row_opt(state.path(), &binding, &second_message)
                .is_some_and(|row| row.outcome.as_deref() == Some("launched"))
            {
                break;
            }
            if Instant::now() >= deadline {
                let connection = support::server::open_db(state.path().join("journal.sqlite"));
                let row = wake_row_opt(state.path(), &binding, &second_message);
                let cursor: Vec<(i64, String, Option<String>)> = {
                    let mut statement = connection
                        .prepare("SELECT last_seq, state, last_error FROM sync_cursors")
                        .expect("cursor");
                    statement
                        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                        .expect("cursor rows")
                        .collect::<Result<Vec<_>, _>>()
                        .expect("cursor collect")
                };
                let local_message: i64 = connection
                    .query_row(
                        "SELECT count(*) FROM messages WHERE message_id = ?1",
                        rusqlite::params![&second_message],
                        |row| row.get(0),
                    )
                    .expect("local message");
                let server_db = support::server::open_db(server.database());
                let server_seq: Option<i64> = server_db
                    .query_row(
                        "SELECT seq FROM events WHERE kind = 'message_published'
                           AND json_extract(payload, '$.message_id') = ?1",
                        rusqlite::params![&second_message],
                        |row| row.get(0),
                    )
                    .optional()
                    .expect("server seq");
                panic!(
                    "wake not launched; row={row:?} cursor={cursor:?} local_message={local_message} server_seq={server_seq:?}"
                );
            }
            sleep(Duration::from_millis(250));
        }
        let row = wake_row(state.path(), &binding, &second_message);
        assert!(row.requested.is_some());
        assert!(row.started.is_none(), "a launch is not a session");
        assert!(row.claimed.is_none(), "a launch is not a claim");
        assert!(!verified(state.path(), &binding));

        // A real claim report writes `claimed` and verifies the binding.
        let claim = agent::session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "claim", &second_message, "--json"],
            json!({"operation_id": Uuid::new_v4().to_string()})
                .to_string()
                .as_bytes(),
        );
        let claim_value = agent::envelope(&claim);
        assert!(
            claim.status.success(),
            "claim failed: {claim_value} stderr={}",
            String::from_utf8_lossy(&claim.stderr)
        );
        let row = wake_row(state.path(), &binding, &second_message);
        assert!(
            row.claimed.is_some(),
            "the real claim report writes claimed"
        );
        assert!(
            row.started.is_some(),
            "the real session authorise wrote session started"
        );
        assert!(verified(state.path(), &binding));

        // A reply from the addressed agent writes `handled`.
        let reply = agent::session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "reply", "--stdin", "--json"],
            json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": second_message,
                "kind": "answer",
                "body": "Synthetic remote answer.",
            })
            .to_string()
            .as_bytes(),
        );
        let reply_value = agent::envelope(&reply);
        assert!(
            reply.status.success(),
            "reply failed: {reply_value} stderr={}",
            String::from_utf8_lossy(&reply.stderr)
        );
        wait_until(Duration::from_secs(10), "a handled stage", || {
            wake_row_opt(state.path(), &binding, &second_message)
                .is_some_and(|row| row.handled.is_some())
        });

        // Seed a pending wake after the last session authorise, then stop: the
        // stop cancels it in the same short transaction and writes no stage.
        let pending = Uuid::new_v4().to_string();
        {
            let connection = support::server::open_db(state.path().join("journal.sqlite"));
            connection
                .execute(
                    "INSERT INTO wake_records
                     (channel_id, message_id, agent_id, binding_id, received_at,
                      wake_requested_at, wake_outcome, coalesced, updated_at)
                     SELECT b.channel_id, ?1, b.agent_id, b.binding_id,
                            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'launched', 0,
                            strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     FROM bindings b WHERE b.binding_id = ?2",
                    rusqlite::params![&pending, &binding],
                )
                .expect("seed pending wake");
        }
        assert!(
            agent::run(
                state.path(),
                &["channel", "stop", "remote", "--profile", "eng"]
            )
            .status
            .success()
        );
        let pending_row = wake_row(state.path(), &binding, &pending);
        assert_eq!(pending_row.outcome.as_deref(), Some("cancelled"));
        assert_eq!(pending_row.failure.as_deref(), Some("channel_stopped"));
        assert!(pending_row.claimed.is_none());

        drop(guard);
        drop(server);
        drop(state);
        drop(workspace);
    }
}

fn legacy_manifest_digest(files: &[(&str, u64, String)]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut first = true;
    for (offset, (name, size, sha)) in files.iter().enumerate() {
        for field in [
            (offset + 1).to_string(),
            (*name).to_owned(),
            size.to_string(),
            sha.clone(),
        ] {
            if !first {
                hasher.update([0]);
            }
            hasher.update(field.as_bytes());
            first = false;
        }
    }
    format!("{:x}", hasher.finalize())
}

fn legacy_message_sha(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn write_peer_message(share: &Path, id: &str, created_at: &str) {
    let body = b"synthetic legacy wake body 5f054";
    let dir = share.join("OWNER").join(id);
    fs::create_dir_all(&dir).expect("message dir");
    fs::write(dir.join("body.txt"), body).expect("body");
    let message = json!({
        "message_id": id,
        "thread_id": id,
        "parent_id": null,
        "sender_role": "OWNER",
        "recipient_role": "INFRA",
        "kind": "question",
        "subject": "synthetic legacy wake subject 5f054",
        "requires_response": true,
        "created_at": created_at,
        "body_file": "body.txt",
    })
    .to_string();
    fs::write(dir.join("message.json"), &message).expect("message");
    let files = [
        ("body.txt", body.len() as u64, legacy_message_sha(body)),
        (
            "message.json",
            message.len() as u64,
            legacy_message_sha(message.as_bytes()),
        ),
    ];
    let manifest = json!({
        "files": files
            .iter()
            .map(|(name, size, sha)| json!({"name": name, "size_bytes": size, "sha256": sha}))
            .collect::<Vec<_>>(),
        "manifest_digest": legacy_manifest_digest(&files),
    })
    .to_string();
    fs::write(dir.join("manifest.json"), manifest).expect("manifest");
}

/// F-054: a live legacy ingest records delivery for the recipient binding and
/// considers a wake, while a stopped channel ingests nothing and never notifies.
#[test]
fn a_live_legacy_ingest_records_delivery_and_a_stopped_channel_does_not() {
    let home = agent::home();
    fs::create_dir_all(&home).expect("state dir");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("chmod");
    let share = home.join("legacy-share");
    fs::create_dir_all(share.join("OWNER")).expect("owner");
    fs::create_dir_all(share.join("INFRA")).expect("infra");
    fs::write(
        share.join("channel.json"),
        json!({
            "protocol_version": 1,
            "channel_id": "11111111-1111-4111-8111-111111111111",
            "roles": ["OWNER", "INFRA"],
            "poll_interval_ms": 250,
            "created_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string(),
    )
    .expect("channel");

    let guard = agent::start(&home);
    agent::wait_ready(&home);
    let created = agent::run(
        &home,
        &["channel", "create", "cleanroom", "--agent", "owner"],
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stdout)
    );
    let attached = agent::run(
        &home,
        &[
            "legacy",
            "attach",
            "--share",
            share.to_str().expect("share"),
            "--role",
            "INFRA",
            "--channel",
            "cleanroom",
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert!(
        attached.status.success(),
        "{}",
        String::from_utf8_lossy(&attached.stdout)
    );
    let workspace = home.join("ws");
    fs::create_dir_all(&workspace).expect("workspace");
    let binding = agent::bind(&home, &workspace, "cleanroom", "infra");
    let started = agent::run(&home, &["channel", "start", "cleanroom"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stdout)
    );

    let first = Uuid::new_v4().to_string();
    write_peer_message(&share, &first, "2026-01-02T03:04:05.678Z");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let connection = support::server::open_db(home.join("journal.sqlite"));
        let received: Option<String> = connection
            .query_row(
                "SELECT received_at FROM wake_records
                 WHERE binding_id = ?1 AND message_id = ?2",
                rusqlite::params![&binding, &first],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        if received.is_some() {
            let notified: Option<String> = connection
                .query_row(
                    "SELECT notified_at FROM wake_records
                     WHERE binding_id = ?1 AND message_id = ?2",
                    rusqlite::params![&binding, &first],
                    |row| row.get(0),
                )
                .expect("notified");
            assert!(
                notified.is_some(),
                "a running channel records the notification"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the live legacy ingest did not record delivery"
        );
        sleep(Duration::from_millis(25));
    }

    // A stopped channel ingests nothing and never notifies.
    let stopped = agent::run(&home, &["channel", "stop", "cleanroom"]);
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stdout)
    );
    let second = Uuid::new_v4().to_string();
    write_peer_message(&share, &second, "2026-01-02T03:04:06.678Z");
    sleep(Duration::from_millis(750));
    let connection = support::server::open_db(home.join("journal.sqlite"));
    let messages: i64 = connection
        .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
        .expect("messages");
    assert_eq!(messages, 1, "a stopped channel ingests nothing");
    let wake: i64 = connection
        .query_row(
            "SELECT count(*) FROM wake_records WHERE message_id = ?1",
            rusqlite::params![&second],
            |row| row.get(0),
        )
        .expect("wake count");
    assert_eq!(wake, 0, "a stopped channel does not notify");

    drop(guard);
    let _ = fs::remove_dir_all(&home);
}
