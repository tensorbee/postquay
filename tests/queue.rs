//! F-026 offline queue and uncertain-send acceptance through the real binary.
//!
//! The Linux flow runs inside a disposable Secret Service and a real
//! `postquay serve` behind a loopback proxy. It kills the daemon mid-send,
//! restarts it, and proves receipt reconciliation, consented replay, the
//! non-consented `not_committed` failure, a generation barrier and the queue
//! operator commands. Synthetic accounts and messages only.

#![cfg(unix)]

mod support;

use serde_json::{Value, json};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::proxy::DroppingProxy;
use support::server::{TestServer, invite, post, private_tempdir, wait_until_ready};

const ORG: &str = "33333333-3333-4333-8333-333333333333";
const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE";
const TEST_NAME: &str = "kill_during_and_before_a_send";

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
    std::fs::create_dir_all(path).expect("create directory");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
}

struct ServiceGuard {
    child: Child,
}

impl ServiceGuard {
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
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

fn start_daemon(home: &Path) -> ServiceGuard {
    let child = command(home)
        .args(["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service");
    let guard = ServiceGuard { child };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run(home, &["service", "status"]);
        let value = envelope(&output);
        if value["data"]["state"].as_str() == Some("running") {
            return guard;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready: {value}");
        }
        sleep(Duration::from_millis(25));
    }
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

fn session_run(home: &Path, cwd: &Path, binding: &str, args: &[&str]) -> Output {
    command(home)
        .current_dir(cwd)
        .args(session_args(binding, args))
        .output()
        .expect("run session")
}

fn session_run_stdin(home: &Path, cwd: &Path, binding: &str, args: &[&str], input: &str) -> Output {
    let mut child = command(home)
        .current_dir(cwd)
        .args(session_args(binding, args))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn session");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .or_else(|error| match error.kind() {
            // The command refused its arguments without reading its input.
            std::io::ErrorKind::BrokenPipe => Ok(()),
            _ => Err(error),
        })
        .expect("write stdin");
    child.wait_with_output().expect("wait for session")
}

struct SessionGuard(Option<Child>);

impl SessionGuard {
    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take()
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_session_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &str,
) -> SessionGuard {
    let mut guard = SessionGuard(Some(
        command(home)
            .current_dir(cwd)
            .args(session_args(binding, args))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn session"),
    ));
    guard
        .0
        .as_mut()
        .expect("session child")
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .or_else(|error| match error.kind() {
            // The command refused its arguments without reading its input.
            std::io::ErrorKind::BrokenPipe => Ok(()),
            _ => Err(error),
        })
        .expect("write stdin");
    guard
}

fn admin_token(server: &TestServer) -> String {
    let (status, body) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "invite": invite(server.address, "synthetic-subject", None),
            "device": {"hostname_label": "synthetic-queue-admin", "platform": "linux"},
        }),
        None,
    );
    assert_eq!(status, 200, "admin exchange failed: {body}");
    body["access_token"]
        .as_str()
        .expect("admin access token")
        .to_owned()
}

fn message_count(server: &TestServer, channel_id: &str, message_id: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT count(*) FROM messages WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![channel_id, message_id],
            |row| row.get(0),
        )
        .expect("messages")
}

fn receipt_count(server: &TestServer, operation_id: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT count(*) FROM message_receipts WHERE operation_id = ?1",
            rusqlite::params![operation_id],
            |row| row.get(0),
        )
        .expect("receipts")
}

fn wait_for<F>(label: &str, mut ready: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if ready() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {label}");
        }
        sleep(Duration::from_millis(50));
    }
}

fn wait_profile_offline(home: &Path) {
    // Force one remote probe so the worker records the failure instead of
    // waiting for the 30 s poll tick.
    let _ = run(home, &["channel", "list", "--all"]);
    wait_for("the profile to read offline", || {
        let output = run(home, &["profile", "list", "--all"]);
        let value = envelope(&output);
        value["data"]["profiles"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["observed_state"].as_str() == Some("offline"))
        })
    });
}

fn receipt(home: &Path, cwd: &Path, binding: &str, operation_id: &str) -> Value {
    let output = session_run(
        home,
        cwd,
        binding,
        &["agent", "receipt", operation_id, "--json"],
    );
    envelope(&output)
}

fn wait_receipt_state(
    home: &Path,
    cwd: &Path,
    binding: &str,
    operation_id: &str,
    state: &str,
) -> Value {
    let mut last = Value::Null;
    wait_for(&format!("receipt {operation_id} to read {state}"), || {
        last = receipt(home, cwd, binding, operation_id);
        last["data"]["state"].as_str() == Some(state)
    });
    last
}

fn queue(home: &Path) -> Value {
    ok(home, &["queue", "list", "--json"])
}

fn queue_text(home: &Path) -> String {
    queue(home).to_string()
}

fn question(operation_id: &str, subject: &str, body: &str, allow_queue: bool) -> String {
    json!({
        "operation_id": operation_id,
        "to": "builder",
        "kind": "question",
        "subject": subject,
        "body": body,
        "requires_response": true,
        "allow_queue": allow_queue,
    })
    .to_string()
}

#[test]
fn kill_during_and_before_a_send() {
    if std::env::var_os(ENV_MARKER).is_none() {
        if !tools_available() {
            crate::support::skip::no_secret_service();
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
        assert!(status.success(), "the disposable queue flow failed");
        return;
    }
    run_flow();
}

fn run_flow() {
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
    let status = keyring.wait().expect("wait for gnome-keyring-daemon");
    assert!(status.success(), "gnome-keyring-daemon failed to start");
    sleep(Duration::from_millis(500));

    let server_dir = private_tempdir();
    let config_path = server_dir.path().join("server.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n\
             [auth]\n\
             access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
             [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
             admin = \"synthetic-subject\"\n",
            server_dir.path().display(),
        ),
    )
    .expect("write server config");
    let mut server = TestServer::start(&config_path, server_dir);
    wait_until_ready(server.address);
    let proxy = DroppingProxy::start(server.address, 0);
    let proxy_origin = format!("http://{}", proxy.address());
    server.pin_origin_as(&config_path, &proxy_origin);

    let home = private_tempdir();
    let mut daemon = start_daemon(home.path());
    let login = run(
        home.path(),
        &[
            "connect",
            &format!(
                "{proxy_origin}/join/{}",
                invite(server.address, "synthetic-subject", None)
            ),
            "--profile",
            "eng",
            "--yes",
            "--json",
        ],
    );
    let login_value = envelope(&login);
    assert!(
        login.status.success(),
        "login failed: {login_value} stderr={}",
        String::from_utf8_lossy(&login.stderr)
    );
    let device_id = login_value["data"]["device"]["device_id"]
        .as_str()
        .expect("device id")
        .to_owned();
    let ops_login = run(
        home.path(),
        &[
            "connect",
            &format!(
                "{proxy_origin}/join/{}",
                invite(server.address, "synthetic-subject", None)
            ),
            "--profile",
            "ops",
            "--yes",
            "--json",
        ],
    );
    let ops_value = envelope(&ops_login);
    assert!(
        ops_login.status.success(),
        "the second login failed: {ops_value}"
    );
    let ops_account_id = ops_value["data"]["account"]["account_id"]
        .as_str()
        .expect("ops account")
        .to_owned();

    let channel = ok(
        home.path(),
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
    let remote_channel_id = channel["data"]["remote_channel_id"]
        .as_str()
        .expect("remote channel id")
        .to_owned();
    ok(
        home.path(),
        &["channel", "start", "remote", "--profile", "eng"],
    );
    let token = admin_token(&server);
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{remote_channel_id}/invitations"),
        &json!({"intended_account_id": ops_account_id, "agent_name": "builder"}),
        Some(&token),
    );
    assert_eq!(status, 201, "invitation failed: {invitation}");
    let invite = invitation["invite"].as_str().expect("invite").to_owned();
    // `channel join` is an operator command.
    let mut join_guard = SessionGuard(Some(
        command(home.path())
            .args(["channel", "join", "--profile", "ops", "--stdin", "--yes"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn join"),
    ));
    join_guard
        .0
        .as_mut()
        .expect("join child")
        .stdin
        .take()
        .expect("join stdin")
        .write_all(format!("{invite}\n").as_bytes())
        .or_else(|error| match error.kind() {
            std::io::ErrorKind::BrokenPipe => Ok(()),
            _ => Err(error),
        })
        .expect("write invite");
    let joined = join_guard
        .0
        .take()
        .expect("join child")
        .wait_with_output()
        .expect("join");
    let joined_value = envelope(&joined);
    assert!(
        joined.status.success(),
        "join failed: {joined_value} stderr={}",
        String::from_utf8_lossy(&joined.stderr)
    );

    let workspace = tempfile::tempdir().expect("workspace");
    let bound = ok(
        home.path(),
        &[
            "bind",
            workspace.path().to_str().expect("path"),
            "--channel",
            "remote",
            "--profile",
            "eng",
            "--agent",
            "infra",
        ],
    );
    let binding = bound["data"]["binding"]
        .as_str()
        .expect("binding")
        .to_owned();

    // Scenario A: the POST commits and the response is held. Kill the daemon
    // mid-send, restart, and let the start-of-daemon reconciliation settle the
    // row from the server receipt.
    let operation_a = uuid::Uuid::new_v4().to_string();
    proxy.hold_next_publish_response();
    let mut sender = spawn_session_stdin(
        home.path(),
        workspace.path(),
        &binding,
        &["agent", "send", "--stdin", "--json"],
        &question(&operation_a, "Kill during send", "Synthetic A", true),
    );
    wait_for("the committed receipt", || {
        receipt_count(&server, &operation_a) == 1
    });
    daemon.kill();
    sender.kill_and_wait();
    daemon = start_daemon(home.path());
    let accepted_a = wait_receipt_state(
        home.path(),
        workspace.path(),
        &binding,
        &operation_a,
        "accepted",
    );
    let message_a = accepted_a["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    assert!(
        accepted_a["data"]["remote_seq"]
            .as_i64()
            .is_some_and(|seq| seq >= 1),
        "{accepted_a}"
    );
    assert_eq!(
        message_count(&server, &remote_channel_id, &message_a),
        1,
        "the committed message appears exactly once"
    );
    assert_eq!(
        queue(home.path())["data"]["queued"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "no settled row remains queued"
    );

    // Scenario B: stop the server, commit two consented rows without a
    // network call, then flip one to non-consented. Restarting replays the
    // consented row with the same IDs and fails the other `not_committed`.
    let (_, _, directory) = server.stop_keep_directory();
    wait_profile_offline(home.path());
    let operation_b = uuid::Uuid::new_v4().to_string();
    let operation_c = uuid::Uuid::new_v4().to_string();
    for (operation, body) in [(&operation_b, "Synthetic B"), (&operation_c, "Synthetic C")] {
        let sent = session_run_stdin(
            home.path(),
            workspace.path(),
            &binding,
            &["agent", "send", "--stdin", "--json"],
            &question(operation, "Kill before send", body, true),
        );
        let value = envelope(&sent);
        assert!(sent.status.success(), "queued send failed: {value}");
        assert_eq!(value["data"]["state"].as_str(), Some("queued"));
    }
    {
        let journal = support::server::open_db(home.path().join("journal.sqlite"));
        journal
            .execute(
                "UPDATE outbox SET allow_queue = 0 WHERE operation_id = ?1",
                rusqlite::params![&operation_c],
            )
            .expect("flip consent");
    }
    let listed = queue_text(home.path());
    for shown in [&operation_b, &operation_c] {
        assert!(listed.contains(&**shown), "{listed}");
    }
    for content in ["Synthetic B", "Synthetic C", "Kill before send"] {
        assert!(!listed.contains(content), "{listed}");
    }
    daemon.kill();
    server = TestServer::start(&config_path, directory);
    wait_until_ready(server.address);
    daemon = start_daemon(home.path());

    let accepted_b = wait_receipt_state(
        home.path(),
        workspace.path(),
        &binding,
        &operation_b,
        "accepted",
    );
    let message_b = accepted_b["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    assert_eq!(
        accepted_b["data"]["operation_id"].as_str(),
        Some(operation_b.as_str()),
        "the replay keeps the operation ID"
    );
    assert_eq!(
        message_count(&server, &remote_channel_id, &message_b),
        1,
        "the consented replay commits exactly once"
    );
    let failed_c = wait_receipt_state(
        home.path(),
        workspace.path(),
        &binding,
        &operation_c,
        "failed",
    );
    assert_eq!(
        failed_c["data"]["state"].as_str(),
        Some("failed"),
        "{failed_c}"
    );
    assert_eq!(
        failed_c["data"]["result"].as_str(),
        Some("not_committed"),
        "{failed_c}"
    );
    let message_c = failed_c["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    assert_eq!(
        message_count(&server, &remote_channel_id, &message_c),
        0,
        "a non-consented 404 is never replayed"
    );

    // Scenario C: a queued row meets a channel generation change. It is held
    // as a draft in one transaction, never published, and the operator can
    // resubmit (refused while blocked) and discard it.
    let (_, _, directory) = server.stop_keep_directory();
    wait_profile_offline(home.path());
    let operation_d = uuid::Uuid::new_v4().to_string();
    let sent = session_run_stdin(
        home.path(),
        workspace.path(),
        &binding,
        &["agent", "send", "--stdin", "--json"],
        &question(&operation_d, "Generation barrier", "Synthetic D", true),
    );
    let value = envelope(&sent);
    assert!(sent.status.success(), "queued send failed: {value}");
    assert_eq!(value["data"]["state"].as_str(), Some("queued"));
    let message_d = value["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    daemon.kill();
    server = TestServer::start(&config_path, directory);
    wait_until_ready(server.address);
    {
        let database = support::server::open_db(server.database());
        database
            .execute(
                "UPDATE channels SET generation = generation + 1 WHERE channel_id = ?1",
                rusqlite::params![&remote_channel_id],
            )
            .expect("bump generation");
    }
    daemon = start_daemon(home.path());
    wait_for("the held draft", || {
        queue(home.path())["data"]["held"]
            .as_array()
            .is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["operation_id"].as_str() == Some(operation_d.as_str())
                        && row["reason"].as_str() == Some("stale_generation")
                })
            })
    });
    assert_eq!(
        message_count(&server, &remote_channel_id, &message_d),
        0,
        "a held row is never published"
    );
    let listed = queue_text(home.path());
    assert!(listed.contains("stale_generation"), "{listed}");
    assert!(!listed.contains("Synthetic D"), "{listed}");

    let resubmit = run(home.path(), &["queue", "resubmit", &operation_d, "--json"]);
    let resubmit_value = envelope(&resubmit);
    assert!(!resubmit.status.success(), "{resubmit_value}");
    assert_eq!(
        resubmit_value["error"]["code"].as_str(),
        Some("stale_generation")
    );
    let discard = ok(home.path(), &["queue", "discard", &operation_d, "--json"]);
    assert_eq!(discard["data"]["discarded"].as_bool(), Some(true));
    assert_eq!(
        queue(home.path())["data"]["held"].as_array().unwrap().len(),
        0
    );

    // A queued row can also be discarded locally without a remote call.
    let (_, _, _directory) = server.stop_keep_directory();
    wait_profile_offline(home.path());

    // Without explicit consent a known-offline profile refuses before any
    // write and names `allow_queue`; no outbox row exists afterwards.
    let refused_operation = uuid::Uuid::new_v4().to_string();
    let refused = session_run_stdin(
        home.path(),
        workspace.path(),
        &binding,
        &["agent", "send", "--stdin", "--json"],
        &question(&refused_operation, "No consent", "Synthetic", false),
    );
    let refused_value = envelope(&refused);
    assert!(!refused.status.success(), "{refused_value}");
    assert_eq!(
        refused_value["error"]["code"].as_str(),
        Some("remote_unavailable")
    );
    assert!(
        refused_value["error"]["description"]
            .as_str()
            .is_some_and(|description| description.contains("allow_queue")),
        "{refused_value}"
    );
    assert_eq!(refused.status.code(), Some(4));
    {
        let journal = support::server::open_db(home.path().join("journal.sqlite"));
        let rows: i64 = journal
            .query_row(
                "SELECT count(*) FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&refused_operation],
                |row| row.get(0),
            )
            .expect("outbox count");
        assert_eq!(rows, 0, "a refused send writes nothing");
    }

    let operation_e = uuid::Uuid::new_v4().to_string();
    let sent = session_run_stdin(
        home.path(),
        workspace.path(),
        &binding,
        &["agent", "send", "--stdin", "--json"],
        &question(&operation_e, "Discard queued", "Synthetic E", true),
    );
    let value = envelope(&sent);
    assert!(sent.status.success(), "queued send failed: {value}");
    let discard = ok(home.path(), &["queue", "discard", &operation_e, "--json"]);
    assert_eq!(discard["data"]["state"].as_str(), Some("queued"));

    // A consented row past its 24-hour expiry is failed `queue_expired`, shown
    // by `queue list`, and a resubmit refuses with exit 4.
    let operation_f = uuid::Uuid::new_v4().to_string();
    let sent = session_run_stdin(
        home.path(),
        workspace.path(),
        &binding,
        &["agent", "send", "--stdin", "--json"],
        &question(&operation_f, "Expire queued", "Synthetic F", true),
    );
    let value = envelope(&sent);
    assert!(sent.status.success(), "queued send failed: {value}");
    {
        let journal = support::server::open_db(home.path().join("journal.sqlite"));
        journal
            .execute(
                "UPDATE outbox SET expires_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 hour')
                 WHERE operation_id = ?1",
                rusqlite::params![&operation_f],
            )
            .expect("expire row");
    }
    wait_for("the expired queue row", || {
        queue(home.path())["data"]["expired"]
            .as_array()
            .is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["operation_id"].as_str() == Some(operation_f.as_str())
                        && row["result"].as_str() == Some("queue_expired")
                })
            })
    });
    let expired = queue_text(home.path());
    assert!(expired.contains("queue_expired"), "{expired}");
    let failed_f = wait_receipt_state(
        home.path(),
        workspace.path(),
        &binding,
        &operation_f,
        "failed",
    );
    assert_eq!(
        failed_f["data"]["result"].as_str(),
        Some("queue_expired"),
        "{failed_f}"
    );
    let resubmit = run(home.path(), &["queue", "resubmit", &operation_f, "--json"]);
    let resubmit_value = envelope(&resubmit);
    assert!(!resubmit.status.success(), "{resubmit_value}");
    assert_eq!(
        resubmit_value["error"]["code"].as_str(),
        Some("queue_expired")
    );
    // No command sends it any more, so nobody is told to try that again.
    assert_eq!(resubmit_value["error"]["retryable"], false);
    let _ = device_id;
    daemon.kill();
}

/// F-042: a quarantined row is outside the sync queue. It is listed by ID,
/// state and reason only, discarded by full operation ID, and refused by
/// `queue resubmit` with `server_regression` or `channel_purged`. The journal
/// is seeded while the service is stopped; no credential or server is used.
#[test]
fn quarantined_rows_are_listed_discarded_and_refused_for_resubmit() {
    let home = private_tempdir();
    let guard = start_daemon(home.path());
    assert!(run(home.path(), &["service", "stop"]).status.success());
    drop(guard);
    let database = home.path().join("journal.sqlite");
    let connection = support::server::open_db(&database);
    let channel_id = "00000000-0000-4000-8000-0000000000c1";
    let agent_id = "00000000-0000-4000-8000-0000000000a1";
    let regression = "00000000-0000-4000-8000-0000000000f1";
    let purged = "00000000-0000-4000-8000-0000000000f2";
    connection
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, last_error, created_at, updated_at)
             VALUES (?1, 2, 'remote', 'stopped', 'purged', 0, 'channel_purged',
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            rusqlite::params![channel_id],
        )
        .expect("channel");
    for (operation_id, message_id, reason) in [
        (
            regression,
            "00000000-0000-4000-8000-0000000000e1",
            "server_regression",
        ),
        (
            purged,
            "00000000-0000-4000-8000-0000000000e2",
            "channel_purged",
        ),
    ] {
        connection
            .execute(
                "INSERT INTO sync_quarantine
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, source_state, original_reason, reason,
                  quarantined_at)
                 VALUES (?1, ?2, ?3, ?4, 2, 'digest', '{}', '[]', 'queued', 'queued',
                         ?5, '2026-01-01T00:00:00Z')",
                rusqlite::params![channel_id, agent_id, operation_id, message_id, reason],
            )
            .expect("quarantined row");
    }
    drop(connection);

    let guard = start_daemon(home.path());
    let list = ok(home.path(), &["queue", "list", "--json"]);
    assert_eq!(
        list["data"]["quarantined_count"].as_u64(),
        Some(2),
        "{list}"
    );
    let rows = list["data"]["quarantined"].as_array().expect("rows");
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["state"].as_str(), Some("quarantined"));
        assert!(row["reason"].as_str().is_some());
        assert!(row.get("body").is_none(), "no body");
        assert!(row.get("subject").is_none(), "no subject");
        assert!(row.get("payload").is_none(), "no replay payload");
    }

    // A regression row can never be replayed: its generation is gone.
    let refused = run(home.path(), &["queue", "resubmit", regression, "--json"]);
    let refused_value = envelope(&refused);
    assert!(!refused.status.success(), "{refused_value}");
    assert_eq!(
        refused_value["error"]["code"].as_str(),
        Some("server_regression")
    );
    assert_eq!(refused.status.code(), Some(6));

    // A purged channel can never be reattached or resubmitted.
    let refused = run(home.path(), &["queue", "resubmit", purged, "--json"]);
    let refused_value = envelope(&refused);
    assert!(!refused.status.success(), "{refused_value}");
    assert_eq!(
        refused_value["error"]["code"].as_str(),
        Some("channel_purged")
    );
    assert_eq!(refused.status.code(), Some(3));

    let discarded = ok(home.path(), &["queue", "discard", regression, "--json"]);
    assert_eq!(discarded["data"]["discarded"].as_bool(), Some(true));
    assert_eq!(discarded["data"]["state"].as_str(), Some("quarantined"));
    assert_eq!(
        discarded["data"]["reason"].as_str(),
        Some("server_regression")
    );
    let list = ok(home.path(), &["queue", "list", "--json"]);
    assert_eq!(
        list["data"]["quarantined_count"].as_u64(),
        Some(1),
        "{list}"
    );
    assert!(run(home.path(), &["service", "stop"]).status.success());
    drop(guard);
}
