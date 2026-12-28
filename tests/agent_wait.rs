//! F-049 bounded `agent wait`: timeout, new item, stop, revoke, cursor skip and
//! a concurrent read that proves the accept loop stays responsive.

#![cfg(unix)]

mod support;

use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Output};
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
}

impl Harness {
    fn new() -> Self {
        let home = agent::home();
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
        Self {
            home,
            _guard: guard,
            infra_binding,
            owner_binding,
            infra_ws,
            owner_ws,
        }
    }

    fn send_question(&self) -> Value {
        let payload = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": "owner",
            "kind": "question",
            "subject": "Synthetic wait question",
            "body": "Synthetic wait body.",
        });
        let output = agent::session_run_stdin(
            &self.home,
            &self.infra_ws,
            &self.infra_binding,
            &["agent", "send", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "send failed: {value}");
        value
    }

    fn owner_inbox(&self) -> Value {
        let output = agent::session_run_in(
            &self.home,
            &self.owner_ws,
            &self.owner_binding,
            &["agent", "inbox", "--json"],
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "inbox failed: {value}");
        value
    }

    fn owner_wait(&self, args: &[&str]) -> Output {
        agent::session_run_in(&self.home, &self.owner_ws, &self.owner_binding, args)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        agent::cleanup(&self.home);
    }
}

/// Return once the `agent wait` of this session runs and had time to ask.
fn let_it_wait(session: &mut Child) {
    let own = session.id().to_string();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let listing = Command::new("ps")
            .args(["-A", "-o", "pid=,ppid=,args="])
            .output()
            .expect("ps");
        let waits = String::from_utf8_lossy(&listing.stdout)
            .lines()
            .any(|line| {
                let ours = line.split_whitespace().take(2).any(|id| id == own);
                ours && line.contains(" agent wait ") && !line.contains(" session ")
            });
        if waits {
            break;
        }
        assert!(Instant::now() < deadline, "the wait never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(400));
    assert!(session.try_wait().expect("session").is_none(), "it waits");
}

#[test]
fn wait_times_out_with_ids_only_and_no_content() {
    let harness = Harness::new();
    harness.send_question();
    let inbox = harness.owner_inbox();
    let head = inbox["data"]["head_seq"].as_i64().expect("head_seq");

    let output = harness.owner_wait(&["agent", "wait", "--timeout", "1", "--json"]);
    assert!(
        output.status.success(),
        "wait failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = agent::envelope(&output);
    assert_eq!(value["data"]["reason"].as_str(), Some("timeout"));
    assert_eq!(value["data"]["after_seq"].as_i64(), Some(head));
    assert!(value["data"]["waited_seconds"].as_u64().unwrap_or(0) >= 1);
    assert!(value["data"]["item"].is_null());
    assert!(
        value["context"]["commands"]
            .as_array()
            .expect("commands")
            .iter()
            .any(|command| command.as_str() == Some("wait"))
    );
}

#[test]
fn wait_returns_a_new_item_with_ids_only() {
    let harness = Harness::new();
    harness.send_question();
    let head = harness.owner_inbox()["data"]["head_seq"].to_string();
    let (mut child, _session) = agent::spawn_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &[
            "agent",
            "wait",
            "--timeout",
            "5",
            "--after-seq",
            &head,
            "--json",
        ],
    );
    let_it_wait(&mut child);
    let sent = harness.send_question();
    let output = child.wait_with_output().expect("wait output");
    assert!(
        output.status.success(),
        "wait failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = agent::envelope(&output);
    assert_eq!(value["data"]["reason"].as_str(), Some("new_item"));
    let item = &value["data"]["item"];
    assert_eq!(
        item["message_id"].as_str(),
        sent["data"]["message_id"].as_str()
    );
    assert_eq!(
        item["thread_id"].as_str(),
        sent["data"]["thread_id"].as_str()
    );
    assert_eq!(item["kind"].as_str(), Some("question"));
    assert_eq!(item["requires_response"].as_bool(), Some(true));
    // The hint never carries content.
    assert!(item.get("body").is_none());
    assert!(item.get("subject").is_none());
    assert!(item.get("sender").is_none());
}

#[test]
fn wait_reports_a_stopped_channel_instead_of_a_timeout() {
    let harness = Harness::new();
    harness.send_question();
    let (mut child, _session) = agent::spawn_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &["agent", "wait", "--timeout", "10", "--json"],
    );
    let_it_wait(&mut child);
    let stopped = agent::run(&harness.home, &["channel", "stop", "cleanroom"]);
    assert!(
        stopped.status.success(),
        "channel stop: {}",
        String::from_utf8_lossy(&stopped.stdout)
    );
    let output = child.wait_with_output().expect("wait output");
    assert_eq!(output.status.code(), Some(4));
    let value = agent::envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("channel_stopped"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert!(value.get("data").is_none() || value["data"].is_null());
}

#[test]
fn wait_reports_a_revoked_session_instead_of_a_timeout() {
    let harness = Harness::new();
    harness.send_question();
    let (mut child, session_id) = agent::spawn_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &["agent", "wait", "--timeout", "10", "--json"],
    );
    let_it_wait(&mut child);
    let revoked = agent::run(&harness.home, &["session", "revoke", &session_id]);
    assert!(
        revoked.status.success(),
        "session revoke: {}",
        String::from_utf8_lossy(&revoked.stdout)
    );
    let output = child.wait_with_output().expect("wait output");
    assert_eq!(output.status.code(), Some(5));
    let value = agent::envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("session_revoked"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
}

#[test]
fn wait_skips_items_at_or_below_after_seq() {
    let harness = Harness::new();
    harness.send_question();
    let head = harness.owner_inbox()["data"]["head_seq"]
        .as_i64()
        .expect("head_seq");

    // `head - 1` still sees the head item.
    let output = harness.owner_wait(&[
        "agent",
        "wait",
        "--timeout",
        "1",
        "--after-seq",
        &(head - 1).to_string(),
        "--json",
    ]);
    assert!(output.status.success(), "wait failed");
    let value = agent::envelope(&output);
    assert_eq!(value["data"]["reason"].as_str(), Some("new_item"));

    // `head` has nothing above it.
    let output = harness.owner_wait(&[
        "agent",
        "wait",
        "--timeout",
        "1",
        "--after-seq",
        &head.to_string(),
        "--json",
    ]);
    assert!(output.status.success(), "wait failed");
    let value = agent::envelope(&output);
    assert_eq!(value["data"]["reason"].as_str(), Some("timeout"));
    assert!(value["data"]["item"].is_null());

    // A number that nothing has reached is from before the server was restored.
    let lost = (head + 1).to_string();
    let output = harness.owner_wait(&["agent", "wait", "--after-seq", &lost, "--json"]);
    let value = agent::envelope(&output);
    assert_eq!(value["data"]["reason"].as_str(), Some("position_lost"));
    assert!(value["data"]["item"].is_null());
}

#[test]
fn wait_bounds_are_refused_before_dispatch() {
    for seconds in ["0", "301"] {
        let output = agent::run(
            &agent::home(),
            &["agent", "wait", "--timeout", seconds, "--json"],
        );
        assert_eq!(output.status.code(), Some(2), "{seconds}");
        assert_eq!(
            agent::envelope(&output)["error"]["code"].as_str(),
            Some("invalid_payload"),
            "{seconds}"
        );
    }
    // 300 is accepted by the parser and then fails closed without a session.
    let output = agent::run(
        &agent::home(),
        &["agent", "wait", "--timeout", "300", "--json"],
    );
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(
        agent::envelope(&output)["error"]["code"].as_str(),
        Some("session_required")
    );
}

#[test]
fn wait_reports_a_channel_archive_instead_of_a_timeout() {
    let harness = Harness::new();
    harness.send_question();
    let (mut child, _session) = agent::spawn_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &["agent", "wait", "--timeout", "10", "--json"],
    );
    let_it_wait(&mut child);
    // The server archive is observed locally as `archived`; the wait must
    // return its documented refusal, never a timeout.
    let connection =
        rusqlite::Connection::open(harness.home.join("journal.sqlite")).expect("open journal");
    connection
        .execute(
            "UPDATE channels SET desired_state = 'stopped', observed_state = 'archived'
             WHERE name = 'cleanroom' AND profile_id IS NULL",
            [],
        )
        .expect("archive channel");
    drop(connection);
    let output = child.wait_with_output().expect("wait output");
    assert_eq!(output.status.code(), Some(2));
    let value = agent::envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("channel_not_open"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert!(value.get("data").is_none() || value["data"].is_null());
}

#[test]
fn wait_reports_a_local_purge_instead_of_a_timeout() {
    let harness = Harness::new();
    harness.send_question();
    let (mut child, _session) = agent::spawn_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &["agent", "wait", "--timeout", "10", "--json"],
    );
    let_it_wait(&mut child);
    // A purge deletes the bindings and marks the channel purged, exactly as
    // `bindings::apply_purged` does; the session's binding no longer exists.
    let connection =
        rusqlite::Connection::open(harness.home.join("journal.sqlite")).expect("open journal");
    let channel_id: String = connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = 'cleanroom' AND profile_id IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("channel id");
    connection
        .execute(
            "DELETE FROM bindings WHERE channel_id = ?1",
            rusqlite::params![channel_id],
        )
        .expect("delete bindings");
    connection
        .execute(
            "UPDATE channels SET desired_state = 'stopped', observed_state = 'purged'
             WHERE channel_id = ?1",
            rusqlite::params![channel_id],
        )
        .expect("purge channel");
    drop(connection);
    let output = child.wait_with_output().expect("wait output");
    assert_eq!(output.status.code(), Some(5));
    let value = agent::envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("session_invalid"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert!(value.get("data").is_none() || value["data"].is_null());
}

#[test]
fn a_pending_wait_does_not_block_other_reads() {
    let harness = Harness::new();
    harness.send_question();
    let (mut child, _session) = agent::spawn_session(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &["agent", "wait", "--timeout", "5", "--json"],
    );
    let_it_wait(&mut child);
    let started = Instant::now();
    let status = agent::run(&harness.home, &["service", "status"]);
    let elapsed = started.elapsed();
    assert!(
        status.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status.stdout)
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "a pending wait blocked status for {elapsed:?}"
    );
    let output = child.wait_with_output().expect("wait output");
    assert!(output.status.success());
    assert_eq!(
        agent::envelope(&output)["data"]["reason"].as_str(),
        Some("timeout")
    );
}
