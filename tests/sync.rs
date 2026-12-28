//! F-024 operator sync surface through the real `postquay service start` binary.
//!
//! The journal is seeded directly with a synthetic signed-out profile and a
//! remote channel. A signed-in one would make the service ask the keychain of
//! whoever runs the test. No identity provider or remote server is contacted;
//! the cursor/repair state is read from the journal.

mod support;
use support::agent::scratch;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let path = scratch::dir(format!("pq-sync-{}-{}", std::process::id(), &id[..8]));
    fs::create_dir_all(&path).expect("state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    path
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        .output()
        .expect("run postquay")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

struct ServiceGuard(Child);

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn start(home: &Path) -> ServiceGuard {
    ServiceGuard(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "start"])
            .env("POSTQUAY_HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service"),
    )
}

fn wait_ready(home: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run(home, &["service", "status"]);
        if envelope(&output)["data"]["state"].as_str() == Some("running") {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready");
        }
        sleep(Duration::from_millis(25));
    }
}

fn stop(home: &Path, mut guard: ServiceGuard) {
    assert!(run(home, &["service", "stop"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if guard.0.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = guard.0.kill();
            panic!("service did not exit");
        }
        sleep(Duration::from_millis(25));
    }
}

const PROFILE_ID: &str = "00000000-0000-4000-8000-0000000000f1";
const DEVICE_ID: &str = "00000000-0000-4000-8000-0000000000d1";
const CHANNEL_ID: &str = "00000000-0000-4000-8000-0000000000c1";
const AGENT_ID: &str = "00000000-0000-4000-8000-0000000000a1";

fn seed(database: &Path) {
    let connection = rusqlite::Connection::open(database).expect("open journal");
    let timestamp = "2026-01-01T00:00:00Z";
    connection
        .execute(
            "INSERT INTO profiles
             (profile_id, name, origin, account_id, device_id, credential_ref,
              desired_state, observed_state, created_at, updated_at)
             VALUES (?1, 'ops', 'https://comms.example.test', ?2, ?3,
                     'postquay/synthetic', 'signed_out', 'signed_out', ?4, ?4)",
            rusqlite::params![
                PROFILE_ID,
                "00000000-0000-4000-8000-0000000000e1",
                DEVICE_ID,
                timestamp
            ],
        )
        .expect("profile");
    connection
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, profile_id, remote_channel_id, created_at, updated_at)
             VALUES (?1, 1, 'remote', 'running', 'offline', 0, ?2, ?3, ?4, ?4)",
            rusqlite::params![CHANNEL_ID, PROFILE_ID, CHANNEL_ID, timestamp],
        )
        .expect("channel");
    connection
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, 'infra', ?2)",
            rusqlite::params![AGENT_ID, timestamp],
        )
        .expect("agent");
    connection
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES (?1, ?2, 'infra', ?3, 1, 'remote_self')",
            rusqlite::params![CHANNEL_ID, AGENT_ID, timestamp],
        )
        .expect("membership");
    connection
        .execute(
            "INSERT INTO sync_cursors
             (channel_id, device_id, last_seq, snapshot_head, state, last_error, updated_at)
             VALUES (?1, ?2, 2, 7, 'blocked', 'sequence_gap', ?3)",
            rusqlite::params![CHANNEL_ID, DEVICE_ID, timestamp],
        )
        .expect("cursor");
    connection
        .execute(
            "INSERT INTO outbox
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, remote_seq, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, 'digest', '[]', 'accepted', 2, ?5, ?5)",
            rusqlite::params![
                CHANNEL_ID,
                AGENT_ID,
                Uuid::new_v4().to_string(),
                Uuid::new_v4().to_string(),
                timestamp
            ],
        )
        .expect("outbox receipt");
}

fn cursor(database: &Path) -> (String, i64, Option<i64>, Option<String>) {
    let connection = rusqlite::Connection::open(database).expect("open journal");
    connection
        .query_row(
            "SELECT state, last_seq, snapshot_head, last_error
             FROM sync_cursors WHERE channel_id = ?1 AND device_id = ?2",
            rusqlite::params![CHANNEL_ID, DEVICE_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("cursor row")
}

fn outbox(database: &Path) -> (String, Option<i64>) {
    let connection = rusqlite::Connection::open(database).expect("open journal");
    connection
        .query_row(
            "SELECT state, remote_seq FROM outbox WHERE channel_id = ?1",
            rusqlite::params![CHANNEL_ID],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("outbox row")
}

#[test]
fn sync_status_and_repair_preserve_receipts_across_a_restart() {
    let home = home();
    let database = home.join("journal.sqlite");

    // Create the current local journal, then seed the synthetic remote channel
    // while stopped. F-042 owns local migration 12; none of the server lifecycle
    // tables appear locally.
    let guard = start(&home);
    wait_ready(&home);
    stop(&home, guard);
    {
        let connection = rusqlite::Connection::open(&database).expect("open journal");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("journal version");
        assert_eq!(version, 20, "the newest local migration");
        for table in ["channel_lifecycle", "lifecycle_tickets", "lifecycle_audit"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("table lookup");
            assert!(!exists, "{table} is server-only");
        }
    }
    seed(&database);

    let guard = start(&home);
    wait_ready(&home);

    let output = run(&home, &["sync", "status", "--json"]);
    assert!(output.status.success(), "{output:?}");
    let status = envelope(&output);
    assert_eq!(status["ok"].as_bool(), Some(true), "{status}");
    let channel = &status["data"]["channels"][0];
    assert_eq!(channel["name"].as_str(), Some("remote"));
    assert_eq!(channel["profile"].as_str(), Some("ops"));
    assert_eq!(channel["state"].as_str(), Some("blocked"));
    assert_eq!(channel["last_seq"].as_i64(), Some(2));
    assert_eq!(channel["snapshot_head"].as_i64(), Some(7));
    assert_eq!(channel["last_error"].as_str(), Some("sequence_gap"));
    assert!(
        channel["head_seq"].is_null(),
        "head_seq is null until this daemon fetches a page"
    );
    assert!(channel["lag"].is_null());

    let output = run(
        &home,
        &[
            "sync",
            "repair",
            "--channel",
            "remote",
            "--profile",
            "ops",
            "--json",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let repaired = envelope(&output);
    assert_eq!(repaired["ok"].as_bool(), Some(true), "{repaired}");
    assert_eq!(repaired["data"]["state"].as_str(), Some("snapshot"));
    assert_eq!(repaired["data"]["repaired"].as_bool(), Some(true));

    let (state, last_seq, snapshot_head, last_error) = cursor(&database);
    assert_eq!(state, "snapshot");
    assert_eq!(
        last_seq, 0,
        "repair rebuilds from the first visible sequence"
    );
    assert_eq!(snapshot_head, None, "repair clears the pinned head");
    assert_eq!(last_error, None);
    assert_eq!(outbox(&database), ("accepted".to_owned(), Some(2)));

    stop(&home, guard);

    // The repair survives a restart and the receipt is still intact.
    let guard = start(&home);
    wait_ready(&home);
    let output = run(&home, &["sync", "status", "--json"]);
    assert!(output.status.success(), "{output:?}");
    let status = envelope(&output);
    let channel = &status["data"]["channels"][0];
    assert_eq!(channel["state"].as_str(), Some("snapshot"));
    assert!(channel["snapshot_head"].is_null());
    assert_eq!(outbox(&database), ("accepted".to_owned(), Some(2)));
    stop(&home, guard);

    let _ = fs::remove_dir_all(&home);
}

/// The real-server acceptance demonstration for F-024. It runs only inside a
/// disposable Secret Service, like the F-023 proxy flow, and never touches the
/// developer keyring. A second synthetic account publishes through the real
/// `POST /v1/channels/{id}/messages`; the daemon ingests through the real
/// client, is killed and restarted, and the operator surfaces read the journal.
#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use support::proxy::DroppingProxy;
    use support::server::{
        TestServer, get, invite, invite_link, post, private_tempdir, wait_until_ready,
    };

    const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_SYNC";
    const ORG: &str = "33333333-3333-4333-8333-333333333333";
    const TEST_A: &str = "acceptance::three_messages_ingest_once_across_a_restart";
    const TEST_B: &str = "acceptance::repair_rebuilds_a_multipage_snapshot_across_a_restart";
    const TEST_C: &str = "acceptance::a_retired_marker_without_a_local_copy_becomes_a_placeholder";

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

    /// Re-exec this test inside a disposable dbus session. Returns false in the
    /// parent when the tools are missing (after printing an explicit skip).
    fn enter_disposable(test_name: &str) -> bool {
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
        let status = Command::new("dbus-run-session")
            .arg("--")
            .arg(std::env::current_exe().expect("current test binary"))
            .arg(test_name)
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
            "the disposable Secret Service sync flow failed"
        );
        false
    }

    fn private_dir(path: &Path) {
        std::fs::create_dir_all(path).expect("create directory");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }

    fn write_config(directory: &Path, listen: &str, origin: &str) -> PathBuf {
        let config = directory.join("server.toml");
        let text = format!(
            "public_origin = \"{origin}\"\n\
             [server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
             [auth]\n\
             access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
             [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
             admin = \"synthetic-subject\"\n",
            directory.display(),
        );
        std::fs::write(&config, text).expect("write server config");
        config
    }

    struct DaemonGuard {
        child: Child,
    }

    impl Drop for DaemonGuard {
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

    fn start_daemon(home: &Path) -> DaemonGuard {
        let child = command(home)
            .args(["service", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service");
        let guard = DaemonGuard { child };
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

    fn kill_daemon(mut guard: DaemonGuard) {
        let _ = guard.child.kill();
        let _ = guard.child.wait();
    }

    fn stop_daemon(home: &Path, mut guard: DaemonGuard) {
        assert!(run(home, &["service", "stop"]).status.success());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if guard.child.try_wait().expect("try_wait").is_some() {
                return;
            }
            if Instant::now() >= deadline {
                let _ = guard.child.kill();
                panic!("service did not exit");
            }
            sleep(Duration::from_millis(25));
        }
    }

    fn start_gnome_keyring() {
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
            .expect("admin access token")
            .to_owned()
    }

    fn exchange(server: &TestServer, subject: &str, hostname: &str) -> Value {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, subject, ORG),
                "device": {"hostname_label": hostname, "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "exchange {subject} failed: {body}");
        body
    }

    fn access(value: &Value) -> String {
        value["access_token"]
            .as_str()
            .expect("access token")
            .to_owned()
    }

    fn add_member(server: &TestServer, admin_token: &str, subject: &str) {
        let (status, body) = post(
            server.address,
            "/v1/admin/members",
            &json!({
                "role": "member",
                "kind": "human",
                "name": subject,
            }),
            Some(admin_token),
        );
        assert_eq!(status, 201, "add member failed: {body}");
    }

    fn invite_and_redeem(
        server: &TestServer,
        admin_token: &str,
        b_token: &str,
        b_account: &str,
        channel_id: &str,
    ) -> String {
        let (status, invitation) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/invitations"),
            &json!({"intended_account_id": b_account, "agent_name": "builder"}),
            Some(admin_token),
        );
        assert_eq!(status, 201, "invitation creation failed: {invitation}");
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
        assert_eq!(status, 201, "session creation failed: {session}");
        session["session_id"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    fn channel_generation(server: &TestServer, token: &str, channel_id: &str) -> i64 {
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
        body: &str,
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
                "subject": "deploy",
                "body": body,
            }),
            Some(token),
        );
        assert_eq!(status, 201, "publish failed: {published}");
        assert_eq!(published["message_id"].as_str(), Some(message_id.as_str()));
        message_id
    }

    /// Publish one standalone status message: a status thread is resolved by
    /// definition and so eligible for a server trim (F-046).
    fn publish_status(
        server: &TestServer,
        token: &str,
        channel_id: &str,
        session_id: &str,
        generation: i64,
        body: &str,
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
                "kind": "status",
                "subject": "synthetic retired subject",
                "body": body,
            }),
            Some(token),
        );
        assert_eq!(status, 201, "publish failed: {published}");
        message_id
    }

    fn history_preview(server: &TestServer, token: &str, channel_id: &str) -> (u16, Value) {
        post(
            server.address,
            &format!("/v1/admin/channels/{channel_id}/history/preview"),
            &json!({"scope": "server", "before": "2030-01-01T00:00:00Z"}),
            Some(token),
        )
    }

    fn trim_request(
        server: &TestServer,
        token: &str,
        channel_id: &str,
        body: &Value,
    ) -> (u16, Value) {
        post(
            server.address,
            &format!("/v1/admin/channels/{channel_id}/history/trim"),
            body,
            Some(token),
        )
    }

    fn wait_for_trim(server: &TestServer, token: &str, job_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, body) = get(
                server.address,
                &format!("/v1/admin/jobs/{job_id}"),
                Some(token),
            );
            assert_eq!(status, 200, "{body}");
            let phase = body["phase"].as_str().unwrap_or_default();
            if matches!(phase, "completed" | "failed" | "cancelled") {
                return body;
            }
            assert!(
                Instant::now() < deadline,
                "the trim job did not reach a terminal phase: {body}"
            );
            sleep(Duration::from_millis(25));
        }
    }

    fn message_placeholder(
        home: &Path,
        message_id: &str,
    ) -> (String, String, Option<String>, Option<String>, Option<i64>) {
        let connection =
            rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
        connection
            .query_row(
                "SELECT subject, body, evicted_at, eviction_reason, remote_seq
                 FROM messages WHERE message_id = ?1",
                rusqlite::params![message_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("message row")
    }

    fn cursor_detail(home: &Path) -> (i64, Option<i64>, Option<i64>, String, Option<String>) {
        let connection =
            rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
        connection
            .query_row(
                "SELECT s.last_seq, s.snapshot_head, s.snapshot_generation, s.state, s.last_error
                 FROM sync_cursors s JOIN channels c ON c.channel_id = s.channel_id
                 WHERE c.name = 'remote'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("cursor row")
    }

    fn inbox_count(home: &Path) -> i64 {
        let connection =
            rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
        connection
            .query_row(
                "SELECT count(*) FROM messages m
                 JOIN channels c ON c.channel_id = m.channel_id
                 WHERE c.name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("inbox count")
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

    /// Locally evict one message the way `history apply` does: clear content,
    /// keep the row and its thread links, and mark it.
    fn evict_message(home: &Path, message_id: &str) {
        let connection =
            rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
        connection
            .execute(
                "UPDATE messages
                 SET subject = '', body = '', manifest_digest = NULL,
                     evicted_at = '2026-02-01T00:00:00Z', eviction_reason = 'local_trim'
                 WHERE message_id = ?1",
                rusqlite::params![message_id],
            )
            .expect("evict message");
        connection
            .execute(
                "DELETE FROM message_attachments WHERE message_id = ?1",
                rusqlite::params![message_id],
            )
            .expect("evict attachments");
    }

    fn message_body(home: &Path, message_id: &str) -> (String, Option<String>) {
        let connection =
            rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
        connection
            .query_row(
                "SELECT body, evicted_at FROM messages WHERE message_id = ?1",
                rusqlite::params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("message row")
    }

    fn wait_lag_zero(home: &Path, limit: Duration) {
        let deadline = Instant::now() + limit;
        loop {
            let output = run(home, &["sync", "status", "--json"]);
            let value = envelope(&output);
            if output.status.success()
                && let Some(channel) = value["data"]["channels"].get(0)
                && channel["lag"].as_i64() == Some(0)
                && channel["state"].as_str() == Some("idle")
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "sync status did not reach lag 0: {value}"
            );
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

    #[test]
    fn three_messages_ingest_once_across_a_restart() {
        if !enter_disposable(TEST_A) {
            return;
        }
        start_gnome_keyring();
        let server_dir = private_tempdir();
        // `serve` binds an ephemeral loopback port and reports the bound
        // address on its readiness line, so the harness never reserves a port
        // and releases it before the server binds (S06 fix finding 7). The
        // configured public origin appears only in invitation links, which
        // this test redeems directly.
        let config = write_config(
            server_dir.path(),
            "127.0.0.1:0",
            "https://comms.example.test",
        );
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let origin = format!("http://{}", server.address);

        let home = private_tempdir();
        let daemon = start_daemon(home.path());
        let login = run(
            home.path(),
            &[
                "connect",
                &invite_link(&origin, "synthetic-subject"),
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

        // F-051: the binding exists before the page arrives, so the ingest
        // transaction records the received and notified stages for it.
        let workspace = private_tempdir();
        let bound = ok(
            home.path(),
            &[
                "bind",
                workspace.path().to_str().expect("workspace"),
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

        // The second synthetic account publishes three messages through the
        // real message route. One body is maximal, so its page exceeds 64 KiB.
        let admin = admin_token(&server);
        add_member(&server, &admin, "subject-b");
        let b = exchange(&server, "subject-b", "host-b");
        let b_token = access(&b);
        let b_account = b["account"]["account_id"]
            .as_str()
            .expect("b account")
            .to_owned();
        let b_agent = invite_and_redeem(&server, &admin, &b_token, &b_account, &remote_channel_id);
        let generation = channel_generation(&server, &b_token, &remote_channel_id);
        let b_session = create_session(&server, &b_token, &remote_channel_id, &b_agent);
        let bodies = [
            "x".repeat(65_536),
            "y".repeat(6_000),
            "third message".to_owned(),
        ];
        let mut message_ids = Vec::new();
        for body in &bodies {
            message_ids.push(publish(
                &server,
                &b_token,
                &remote_channel_id,
                &b_session,
                generation,
                body,
            ));
        }

        // Starting the channel submits catch-up immediately.
        ok(
            home.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        wait_until(Duration::from_secs(20), "three inbox rows", || {
            inbox_count(home.path()) == 3
        });
        wait_lag_zero(home.path(), Duration::from_secs(20));

        // Kill and restart: the persisted cursor resumes and duplicates nothing.
        kill_daemon(daemon);
        let daemon = start_daemon(home.path());
        wait_lag_zero(home.path(), Duration::from_secs(20));
        assert_eq!(inbox_count(home.path()), 3);
        {
            let connection = rusqlite::Connection::open(home.path().join("journal.sqlite"))
                .expect("open journal");
            let staged: i64 = connection
                .query_row(
                    "SELECT count(*) FROM wake_records
                     WHERE binding_id = ?1 AND received_at IS NOT NULL
                       AND notified_at IS NOT NULL",
                    rusqlite::params![&binding],
                    |row| row.get(0),
                )
                .expect("wake stages");
            assert_eq!(
                staged, 3,
                "each addressed message records received and notified at ingest"
            );
        }

        let inbox = envelope(&session_run(
            home.path(),
            workspace.path(),
            &binding,
            &["agent", "inbox", "--json"],
        ));
        assert_eq!(inbox["ok"].as_bool(), Some(true), "{inbox}");
        let inbox_messages = inbox["data"]["messages"]
            .as_array()
            .expect("inbox messages");
        assert_eq!(inbox_messages.len(), 3, "each message appears once");
        let mut inbox_ids: Vec<String> = inbox_messages
            .iter()
            .map(|message| message["message_id"].as_str().expect("id").to_owned())
            .collect();
        inbox_ids.sort();
        let mut expected = message_ids.clone();
        expected.sort();
        assert_eq!(inbox_ids, expected);

        for message_id in &message_ids {
            let thread = envelope(&session_run(
                home.path(),
                workspace.path(),
                &binding,
                &["agent", "thread", message_id, "--json"],
            ));
            assert_eq!(thread["ok"].as_bool(), Some(true), "{thread}");
            let messages = thread["data"]["messages"]
                .as_array()
                .expect("thread messages");
            assert_eq!(messages.len(), 1, "one row per thread message");
            assert_eq!(
                messages[0]["message_id"].as_str(),
                Some(message_id.as_str())
            );
        }

        // F-045: one evicted thread is rehydrated explicitly while the server
        // still holds it; a thread that was never evicted writes nothing.
        let evicted = message_ids[2].clone();
        evict_message(home.path(), &evicted);
        let (body, marker) = message_body(home.path(), &evicted);
        assert_eq!(body, "");
        assert!(marker.is_some());
        let retrieved = ok(
            home.path(),
            &[
                "history",
                "retrieve",
                "--channel",
                "remote",
                "--thread",
                &evicted,
                "--profile",
                "eng",
                "--json",
            ],
        );
        assert_eq!(retrieved["data"]["already_present"].as_bool(), Some(false));
        assert_eq!(retrieved["data"]["counts"]["updated"].as_i64(), Some(1));
        let (body, marker) = message_body(home.path(), &evicted);
        assert_eq!(body, "third message", "the evicted body is restored");
        assert_eq!(marker, None);
        let present = ok(
            home.path(),
            &[
                "history",
                "retrieve",
                "--channel",
                "remote",
                "--thread",
                &message_ids[0],
                "--profile",
                "eng",
                "--json",
            ],
        );
        assert_eq!(present["data"]["already_present"].as_bool(), Some(true));
        assert_eq!(present["data"]["counts"]["updated"].as_i64(), Some(0));

        // An absent thread is the uniform content refusal, never an empty page.
        let absent = run(
            home.path(),
            &[
                "history",
                "retrieve",
                "--channel",
                "remote",
                "--thread",
                &Uuid::new_v4().to_string(),
                "--profile",
                "eng",
                "--json",
            ],
        );
        assert_eq!(absent.status.code(), Some(3), "{absent:?}");
        assert_eq!(
            envelope(&absent)["error"]["code"].as_str(),
            Some("content_unavailable")
        );

        stop_daemon(home.path(), daemon);
        let _ = server.stop_gracefully();
    }

    #[test]
    fn repair_rebuilds_a_multipage_snapshot_across_a_restart() {
        if !enter_disposable(TEST_B) {
            return;
        }
        start_gnome_keyring();
        let server_dir = private_tempdir();
        // Bind the proxy listener before writing the config, so its ephemeral
        // port is known for the public origin, and hand the same listener to
        // the proxy after the server reports its bound address. Neither port
        // is reserved and released before it is bound (S06 fix finding 7).
        let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind the proxy listener");
        let proxy_origin = format!(
            "http://{}",
            proxy_listener.local_addr().expect("proxy address")
        );
        let config = write_config(server_dir.path(), "127.0.0.1:0", &proxy_origin);
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let proxy = DroppingProxy::from_listener(proxy_listener, server.address);

        let home = private_tempdir();
        let daemon = start_daemon(home.path());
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

        let admin = admin_token(&server);
        add_member(&server, &admin, "subject-b");
        let b = exchange(&server, "subject-b", "host-b");
        let b_token = access(&b);
        let b_account = b["account"]["account_id"]
            .as_str()
            .expect("b account")
            .to_owned();
        let b_agent = invite_and_redeem(&server, &admin, &b_token, &b_account, &remote_channel_id);
        let generation = channel_generation(&server, &b_token, &remote_channel_id);
        let b_session = create_session(&server, &b_token, &remote_channel_id, &b_agent);
        // Twelve 60 KiB messages force both the events feed and the snapshot to
        // span several serialized pages.
        let medium = "m".repeat(60_000);
        let mut message_ids = Vec::new();
        for _ in 0..12 {
            message_ids.push(publish(
                &server,
                &b_token,
                &remote_channel_id,
                &b_session,
                generation,
                &medium,
            ));
        }

        ok(
            home.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        wait_until(Duration::from_secs(20), "twelve inbox rows", || {
            inbox_count(home.path()) == 12
        });
        wait_lag_zero(home.path(), Duration::from_secs(20));

        // Move the server generation ahead of the local value, as an archive and
        // a restore do that this computer did not see. The first
        // snapshot page sends no generation and pins the new one, so the
        // repair completes instead of looping on 409.
        {
            let connection = rusqlite::Connection::open(server.database()).expect("database");
            connection
                .execute(
                    "UPDATE channels SET generation = generation + 1 WHERE channel_id = ?1",
                    rusqlite::params![remote_channel_id],
                )
                .expect("bump generation");
        }
        let generation = channel_generation(&server, &b_token, &remote_channel_id);

        // Evict one message before the repair: the snapshot rebuild must keep
        // the placeholder row and never re-download its body.
        let evicted = message_ids[0].clone();
        evict_message(home.path(), &evicted);

        proxy.hold_next_snapshot_after_first_page();
        let repaired = ok(
            home.path(),
            &[
                "sync",
                "repair",
                "--channel",
                "remote",
                "--profile",
                "eng",
                "--json",
            ],
        );
        assert_eq!(repaired["data"]["state"].as_str(), Some("snapshot"));

        // The first snapshot page commits, and stops the channel.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (last_seq, head, pinned_generation, state, last_error) = cursor_detail(home.path());
            if last_seq > 0 && head.is_some() && state == "snapshot" {
                break;
            }
            if Instant::now() >= deadline {
                let status = envelope(&run(home.path(), &["sync", "status", "--json"]));
                panic!(
                    "timed out waiting for the first snapshot page: cursor=({last_seq}, {head:?}, \
                     {pinned_generation:?}, {state}, {last_error:?}) status={status} \
                     requests={:?}",
                    proxy.requests()
                );
            }
            sleep(Duration::from_millis(50));
        }
        let (first_last_seq, pinned_head, pinned_generation, _, _) = cursor_detail(home.path());
        let pinned_head = pinned_head.expect("pinned head");
        let pinned_generation = pinned_generation.expect("pinned generation");

        // It was reopened, so it waits until somebody starts it here. The rebuild
        // then goes on, and the request for its second page is held.
        let desired = || -> String {
            rusqlite::Connection::open(home.path().join("journal.sqlite"))
                .expect("open journal")
                .query_row(
                    "SELECT desired_state FROM channels WHERE name = 'remote'",
                    [],
                    |row| row.get(0),
                )
                .expect("desired state")
        };
        assert_eq!(desired(), "stopped");
        ok(
            home.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        let second = format!("/snapshot?after_seq={first_last_seq}&");
        wait_until(Duration::from_secs(30), "the second page request", || {
            proxy.requests().iter().any(|line| line.contains(&second))
        });

        // A message appended above the pinned head must arrive through the
        // tail replay after the snapshot completes.
        let extra_id = publish(
            &server,
            &b_token,
            &remote_channel_id,
            &b_session,
            generation,
            "tail replay",
        );
        let _ = extra_id;

        kill_daemon(daemon);
        proxy.clear_requests();

        let daemon = start_daemon(home.path());
        wait_until(
            Duration::from_secs(30),
            "the resumed snapshot and tail replay",
            || {
                let (last_seq, head, _generation, state, _) = cursor_detail(home.path());
                state == "idle" && head.is_none() && last_seq == pinned_head + 1
            },
        );
        assert_eq!(inbox_count(home.path()), 13, "one inbox row per message");
        assert_eq!(desired(), "running", "it stops once for one restore");
        wait_lag_zero(home.path(), Duration::from_secs(20));
        let (body, marker) = message_body(home.path(), &evicted);
        assert_eq!(body, "", "a repair never re-downloads an evicted body");
        assert!(marker.is_some(), "the eviction marker survives the repair");

        // The restarted daemon resumed the same pinned head and generation.
        let requests = proxy.requests();
        let resumed = requests.iter().find(|line| {
            line.contains("/snapshot")
                && line.contains(&format!("snapshot_head={pinned_head}"))
                && line.contains(&format!("generation={pinned_generation}"))
                && line.contains(&format!("after_seq={first_last_seq}"))
        });
        assert!(
            resumed.is_some(),
            "the restarted daemon resumed the pinned snapshot: {requests:?}"
        );

        stop_daemon(home.path(), daemon);
        let _ = server.stop_gracefully();
    }

    /// S8-R8/F-046: a device that never cached a message ingests the server's
    /// content-free retired marker, keeps a placeholder (never a blank live
    /// row), advances the cursor and refuses an explicit retrieval.
    #[test]
    fn a_retired_marker_without_a_local_copy_becomes_a_placeholder() {
        if !enter_disposable(TEST_C) {
            return;
        }
        start_gnome_keyring();
        let server_dir = private_tempdir();
        let config = write_config(
            server_dir.path(),
            "127.0.0.1:0",
            "https://comms.example.test",
        );
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let origin = format!("http://{}", server.address);

        let home = private_tempdir();
        let daemon = start_daemon(home.path());
        let login = run(
            home.path(),
            &[
                "connect",
                &invite_link(&origin, "synthetic-subject"),
                "--profile",
                "eng",
                "--yes",
                "--json",
            ],
        );
        assert!(login.status.success(), "login failed: {}", envelope(&login));
        // The daemon creates the channel but does not start syncing yet, so
        // this device has no local copy when the server retires the thread.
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
        let agent_id = channel["data"]["agent_id"]
            .as_str()
            .expect("agent id")
            .to_owned();

        // A fresh admin sign-in for the same synthetic account publishes one
        // status thread and retires it through the real preview/trim routes.
        let admin = admin_token(&server);
        let generation = channel_generation(&server, &admin, &remote_channel_id);
        let session = create_session(&server, &admin, &remote_channel_id, &agent_id);
        let message_id = publish_status(
            &server,
            &admin,
            &remote_channel_id,
            &session,
            generation,
            "synthetic retired body",
        );
        let (status, preview) = history_preview(&server, &admin, &remote_channel_id);
        assert_eq!(status, 200, "{preview}");
        assert_eq!(preview["counts"]["threads"].as_i64(), Some(1));
        let preview_id = preview["preview_id"]
            .as_str()
            .expect("preview id")
            .to_owned();
        let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
        assert_eq!(phrase, format!("TRIM remote {} 1", &remote_channel_id[..8]));
        let (status, request) = trim_request(
            &server,
            &admin,
            &remote_channel_id,
            &json!({
                "operation_id": Uuid::new_v4().to_string(),
                "preview_id": preview_id,
                "confirm": phrase,
            }),
        );
        assert_eq!(status, 200, "{request}");
        let job_id = request["job_id"].as_str().expect("job id").to_owned();
        let terminal = wait_for_trim(&server, &admin, &job_id);
        assert_eq!(terminal["phase"].as_str(), Some("completed"), "{terminal}");

        // The device now ingests the retired marker as its first view of the
        // thread. The cursor advances; the row is a content-free placeholder.
        ok(
            home.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        wait_lag_zero(home.path(), Duration::from_secs(20));
        let (last_seq, _head, _generation, state, _error) = cursor_detail(home.path());
        assert!(last_seq >= 1, "the cursor advanced past the marker");
        assert_eq!(state, "idle");
        let (subject, body, evicted, reason, remote_seq) =
            message_placeholder(home.path(), &message_id);
        assert_eq!(subject, "", "the marker carries no subject");
        assert_eq!(body, "", "the marker carries no body");
        assert!(
            evicted.is_some(),
            "a retired marker without a local copy is a placeholder"
        );
        assert_eq!(reason.as_deref(), Some("server_retirement"));
        assert!(
            remote_seq.is_some(),
            "the placeholder records the message's server sequence"
        );
        let attachments: i64 = {
            let connection =
                rusqlite::Connection::open(home.path().join("journal.sqlite")).expect("journal");
            connection
                .query_row(
                    "SELECT COUNT(*) FROM message_attachments WHERE message_id = ?1",
                    rusqlite::params![message_id],
                    |row| row.get(0),
                )
                .expect("attachments")
        };
        assert_eq!(attachments, 0, "no attachment rows are invented");

        // Explicit retrieval cannot restore content the server no longer has.
        let retrieved = run(
            home.path(),
            &[
                "history",
                "retrieve",
                "--channel",
                "remote",
                "--thread",
                &message_id,
                "--profile",
                "eng",
                "--json",
            ],
        );
        assert_eq!(retrieved.status.code(), Some(3), "{retrieved:?}");
        assert_eq!(
            envelope(&retrieved)["error"]["code"].as_str(),
            Some("content_unavailable")
        );
        // The refused retrieval leaves the placeholder untouched.
        let (subject, body, evicted, reason, _) = message_placeholder(home.path(), &message_id);
        assert_eq!(subject, "");
        assert_eq!(body, "");
        assert!(evicted.is_some());
        assert_eq!(reason.as_deref(), Some("server_retirement"));

        stop_daemon(home.path(), daemon);
        let _ = server.stop_gracefully();
    }
}
