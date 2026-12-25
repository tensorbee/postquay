//! F-047 offline and backup convergence acceptance.
//!
//! A laptop holds full bodies while the desk trims the server. On reconnect the
//! laptop clears the retired bodies, keeps its events and cursor, holds its
//! queued reply `thread_retired`, publishes nothing, and delivers a legitimate
//! new message exactly once. Synthetic accounts, an in-process OIDC issuer, a
//! loopback server and disposable databases only. Time is never overridden; the
//! disposable Secret Service is the F-024 pattern.

mod support;

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::oidc::TestIssuer;
use support::server::{TestServer, get, post, private_tempdir, wait_until_ready};
use uuid::Uuid;

const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_RETIREMENT";
const ENV_MARKER_LARGE: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_RETIREMENT_LARGE";
const ORG: &str = "55555555-5555-4555-8555-555555555555";
const TEST: &str = "a_reconnected_client_clears_retired_bodies";
const TEST_LARGE: &str = "a_large_trim_pages_the_feed_and_clears_every_retired_copy";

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
    enter_disposable_marked(ENV_MARKER, test_name)
}

fn enter_disposable_marked(marker: &str, test_name: &str) -> bool {
    if std::env::var_os(marker).is_some() {
        return true;
    }
    if !tools_available() {
        eprintln!("SKIPPED: no disposable Secret Service");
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
        .env(marker, "1")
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
        "the disposable Secret Service retirement flow failed"
    );
    false
}

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).expect("create directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }
}

fn write_config(directory: &Path, origin: &str, issuer: &TestIssuer) -> PathBuf {
    let config = directory.join("server.toml");
    let text = format!(
        "public_origin = \"{origin}\"\n\
         [server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n\
         [auth]\nissuer = \"{}\"\nclient_id = \"postquay-client\"\n\
         allow_loopback_issuer = true\ndevice_code = true\n\
         access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
         [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
         bootstrap_admin_issuer = \"{}\"\nbootstrap_admin_subject = \"synthetic-subject\"\n",
        directory.display(),
        issuer.issuer(),
        issuer.issuer()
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
    let log = std::fs::File::create(home.join("daemon.log")).expect("daemon log");
    let child = command(home)
        .args(["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn service");
    let guard = DaemonGuard { child };
    let deadline = Instant::now() + Duration::from_secs(15);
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

fn stop_daemon(home: &Path, mut guard: DaemonGuard) {
    assert!(run(home, &["service", "stop"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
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

fn admin_token(issuer: &TestIssuer, server: &TestServer) -> String {
    let token = issuer.browser_token("synthetic-subject", "nonce-admin");
    let (status, body) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "id_token": token,
            "flow": "browser",
            "nonce": "nonce-admin",
            "organisation_id": ORG,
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

fn create_session(server: &TestServer, token: &str, channel_id: &str, agent_id: &str) -> String {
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
            "subject": "synthetic status",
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

fn trim_request(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/history/trim"),
        body,
        Some(token),
    )
}

fn wait_for_trim(server: &TestServer, token: &str, job_id: &str) -> Value {
    wait_for_trim_within(server, token, job_id, Duration::from_secs(15))
}

fn wait_for_trim_within(server: &TestServer, token: &str, job_id: &str, limit: Duration) -> Value {
    let deadline = Instant::now() + limit;
    loop {
        let (status, body) = get(
            server.address,
            &format!("/v1/admin/jobs/{job_id}"),
            Some(token),
        );
        assert_eq!(status, 200, "{body}");
        if matches!(body["phase"].as_str(), Some("completed") | Some("failed")) {
            assert_eq!(body["phase"].as_str(), Some("completed"), "{body}");
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "the trim job did not finish: {body}"
        );
        sleep(Duration::from_millis(25));
    }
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

fn journal(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal")
}

fn message_row(home: &Path, message_id: &str) -> (String, String, Option<String>, Option<String>) {
    journal(home)
        .query_row(
            "SELECT subject, body, evicted_at, eviction_reason
             FROM messages WHERE message_id = ?1",
            rusqlite::params![message_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("message row")
}

fn local_ids(home: &Path) -> (String, String, i64) {
    journal(home)
        .query_row(
            "SELECT c.channel_id, m.agent_id, c.generation
             FROM channels c
             JOIN memberships m ON m.channel_id = c.channel_id AND m.origin = 'remote_self'
             WHERE c.name = 'remote'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("local ids")
}

fn seed_queued_reply(
    home: &Path,
    channel_id: &str,
    agent_id: &str,
    generation: i64,
    reply_to: &str,
    operation_id: &str,
    message_id: &str,
) {
    let payload = json!({
        "kind": "question",
        "recipient": "infra",
        "reply_to": reply_to,
        "subject": "re: synthetic status",
        "body": "queued reply that must never publish",
    })
    .to_string();
    journal(home)
        .execute(
            "INSERT INTO outbox
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, allow_queue, queued_at, expires_at,
              payload, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'synthetic-digest', '[]', 'queued', 1,
                     '2026-01-01T00:00:00Z', '2030-01-01T00:00:00Z', ?6,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            rusqlite::params![
                channel_id,
                agent_id,
                operation_id,
                message_id,
                generation,
                payload
            ],
        )
        .expect("queued reply");
}

#[test]
fn a_reconnected_client_clears_retired_bodies() {
    if !enter_disposable(TEST) {
        return;
    }
    start_gnome_keyring();
    let issuer = TestIssuer::start();
    let server_dir = private_tempdir();
    let config = write_config(server_dir.path(), "https://comms.example.test", &issuer);
    let server = TestServer::start(&config, server_dir);
    wait_until_ready(server.address);
    let origin = format!("http://{}", server.address);

    let home = private_tempdir();
    let daemon = start_daemon(home.path());
    let login = run(
        home.path(),
        &[
            "login",
            "--profile",
            "eng",
            "--origin",
            &origin,
            "--device-code",
            "--yes",
        ],
    );
    assert!(login.status.success(), "login failed: {}", envelope(&login));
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

    // The desk publishes one status thread and the laptop caches its body.
    let admin = admin_token(&issuer, &server);
    let generation = channel_generation(&server, &admin, &remote_channel_id);
    let session = create_session(&server, &admin, &remote_channel_id, &agent_id);
    let retired_id = publish_status(
        &server,
        &admin,
        &remote_channel_id,
        &session,
        generation,
        "retired body that must disappear",
    );
    ok(
        home.path(),
        &["channel", "start", "remote", "--profile", "eng"],
    );
    wait_lag_zero(home.path(), Duration::from_secs(20));
    let (subject, body, evicted, reason) = message_row(home.path(), &retired_id);
    assert_eq!(body, "retired body that must disappear");
    assert_eq!(subject, "synthetic status");
    assert_eq!(evicted, None);
    assert_eq!(reason, None);

    // Stop the laptop, trim the server, and seed one queued reply to the
    // thread. The reply is durable work the daemon must hold, not send.
    stop_daemon(home.path(), daemon);
    let (status, preview) = history_preview(&server, &admin, &remote_channel_id);
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["counts"]["threads"].as_i64(), Some(1));
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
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
    wait_for_trim(&server, &admin, &job_id);

    let (channel_id, local_agent_id, local_generation) = local_ids(home.path());
    let operation_id = Uuid::new_v4().to_string();
    let reply_message_id = Uuid::new_v4().to_string();
    seed_queued_reply(
        home.path(),
        &channel_id,
        &local_agent_id,
        local_generation,
        &retired_id,
        &operation_id,
        &reply_message_id,
    );

    // A legitimate new message lands after the trim. It must be delivered
    // once even though the laptop's cursor predates the retirement.
    let fresh_id = publish_status(
        &server,
        &admin,
        &remote_channel_id,
        &session,
        generation,
        "legitimate new message",
    );

    // Reconnect. The tombstone probe answers, the feed applies before replay,
    // and the queued reply is held `thread_retired` without a publish.
    let daemon = start_daemon(home.path());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let value = ok(home.path(), &["sync", "status", "--json"]);
        let channel = &value["data"]["channels"][0];
        if channel["retirement_applied_revision"].as_i64().unwrap_or(0) >= 1
            && channel["retention_revision"].as_i64().unwrap_or(0) >= 1
        {
            break;
        }
        if Instant::now() >= deadline {
            let (applied, retention, held): (i64, i64, i64) = journal(home.path())
                .query_row(
                    "SELECT c.retirement_applied_revision, c.retention_revision,
                            (SELECT COUNT(*) FROM held_drafts)
                     FROM channels c WHERE c.name = 'remote'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("diagnostics");
            let log = std::fs::read_to_string(home.path().join("daemon.log")).unwrap_or_default();
            panic!(
                "the retirement feed did not apply: status={value} journal=(applied={applied}, retention={retention}, held={held}) log={log}"
            );
        }
        sleep(Duration::from_millis(50));
    }
    wait_lag_zero(home.path(), Duration::from_secs(30));

    // Retired content is cleared into a content-free marker; events, the
    // cursor and the thread shape stay.
    let (subject, body, evicted, reason) = message_row(home.path(), &retired_id);
    assert_eq!(subject, "", "the retired subject is cleared");
    assert_eq!(body, "", "the retired body is cleared");
    assert!(evicted.is_some());
    assert_eq!(reason.as_deref(), Some("server_retirement"));
    let (state, last_seq): (String, i64) = journal(home.path())
        .query_row(
            "SELECT s.state, s.last_seq FROM sync_cursors s
             JOIN channels c ON c.channel_id = s.channel_id WHERE c.name = 'remote'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("cursor");
    assert_eq!(state, "idle");
    assert!(last_seq >= 2, "the cursor advanced past the new message");

    // The legitimate message is present exactly once.
    let (fresh_body, fresh_evicted): (String, Option<String>) = journal(home.path())
        .query_row(
            "SELECT body, evicted_at FROM messages WHERE message_id = ?1",
            rusqlite::params![fresh_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("fresh row");
    assert_eq!(fresh_body, "legitimate new message");
    assert_eq!(fresh_evicted, None);
    let copies: i64 = journal(home.path())
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE body = 'legitimate new message'",
            [],
            |row| row.get(0),
        )
        .expect("copies");
    assert_eq!(copies, 1, "exactly-once delivery");

    // The queued reply is held, never published or failed.
    let queued: i64 = journal(home.path())
        .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))
        .expect("outbox");
    assert_eq!(queued, 0, "the row left the outbox");
    let (held_reason, held_at): (String, String) = journal(home.path())
        .query_row(
            "SELECT reason, held_at FROM held_drafts WHERE operation_id = ?1",
            rusqlite::params![operation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("held draft");
    assert_eq!(held_reason, "thread_retired");
    assert!(!held_at.is_empty());
    let list = ok(home.path(), &["queue", "list", "--json"]);
    let held = list["data"]["held"].as_array().expect("held rows");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["reason"].as_str(), Some("thread_retired"));
    assert!(held[0].get("body").is_none(), "queue list carries no body");

    // The server never saw the reply.
    let server_database = server.database();
    let published: i64 = rusqlite::Connection::open(&server_database)
        .expect("open server database")
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE message_id = ?1",
            rusqlite::params![reply_message_id],
            |row| row.get(0),
        )
        .expect("published count");
    assert_eq!(published, 0, "a retired thread's reply is never sent");

    // `queue resubmit` refuses the held draft; `queue discard` removes it.
    let resubmit = run(home.path(), &["queue", "resubmit", &operation_id, "--json"]);
    assert_eq!(resubmit.status.code(), Some(2), "{resubmit:?}");
    assert_eq!(
        envelope(&resubmit)["error"]["code"].as_str(),
        Some("thread_retired")
    );
    let discard = run(home.path(), &["queue", "discard", &operation_id, "--json"]);
    assert!(discard.status.success(), "{discard:?}");
    let held_after: i64 = journal(home.path())
        .query_row(
            "SELECT COUNT(*) FROM held_drafts WHERE operation_id = ?1",
            rusqlite::params![operation_id],
            |row| row.get(0),
        )
        .expect("held after discard");
    assert_eq!(held_after, 0, "the discarded draft is gone");

    // Status reports counts and revisions, never content.
    let status = ok(home.path(), &["sync", "status", "--json"]);
    let channel = &status["data"]["channels"][0];
    assert_eq!(channel["retired_threads"].as_i64(), Some(1));
    assert!(channel["retention_revision"].as_i64().unwrap_or(0) >= 1);
    assert!(!status.to_string().contains("retired body"));
    assert!(!status.to_string().contains("queued reply"));

    stop_daemon(home.path(), daemon);
    let _ = server.stop_gracefully();
}

/// Finding 1: a trim that retires more than one feed page must be deliverable.
/// The device pages the feed, clears every retired copy and resumes ingest.
#[test]
fn a_large_trim_pages_the_feed_and_clears_every_retired_copy() {
    if !enter_disposable_marked(ENV_MARKER_LARGE, TEST_LARGE) {
        return;
    }
    start_gnome_keyring();
    let issuer = TestIssuer::start();
    let server_dir = private_tempdir();
    let config = write_config(server_dir.path(), "https://comms.example.test", &issuer);
    let server = TestServer::start(&config, server_dir);
    wait_until_ready(server.address);
    let origin = format!("http://{}", server.address);

    let home = private_tempdir();
    let daemon = start_daemon(home.path());
    let login = run(
        home.path(),
        &[
            "login",
            "--profile",
            "eng",
            "--origin",
            &origin,
            "--device-code",
            "--yes",
        ],
    );
    assert!(login.status.success(), "login failed: {}", envelope(&login));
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

    let admin = admin_token(&issuer, &server);
    let generation = channel_generation(&server, &admin, &remote_channel_id);
    let session = create_session(&server, &admin, &remote_channel_id, &agent_id);

    // 120 small standalone status threads: one revision group of 120 records,
    // larger than one 100-record feed page but quick to publish and trim.
    const RETIRED: usize = 120;
    let mut retired_ids = Vec::with_capacity(RETIRED);
    for index in 0..RETIRED {
        retired_ids.push(publish_status(
            &server,
            &admin,
            &remote_channel_id,
            &session,
            generation,
            &format!("retired body {index}"),
        ));
    }

    ok(
        home.path(),
        &["channel", "start", "remote", "--profile", "eng"],
    );
    wait_lag_zero(home.path(), Duration::from_secs(60));
    let cached: i64 = journal(home.path())
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE evicted_at IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("cached messages");
    assert_eq!(cached, RETIRED as i64, "the device cached every message");

    // Stop the device, trim the server, then publish one legitimate message.
    stop_daemon(home.path(), daemon);
    let (status, preview) = history_preview(&server, &admin, &remote_channel_id);
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["counts"]["threads"].as_i64(), Some(RETIRED as i64));
    assert_eq!(preview["counts"]["messages"].as_i64(), Some(RETIRED as i64));
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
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
    let terminal = wait_for_trim_within(&server, &admin, &job_id, Duration::from_secs(30));
    assert_eq!(
        terminal["committed"]["messages"].as_i64(),
        Some(RETIRED as i64)
    );

    // The real route splits the one revision group into two pages and reports
    // the secondary cursor and the completed revision correctly.
    let (status, first_page) = get(
        server.address,
        &format!("/v1/channels/{remote_channel_id}/retirements?after_revision=0"),
        Some(&admin),
    );
    assert_eq!(status, 200, "{first_page}");
    assert_eq!(first_page["records"].as_array().unwrap().len(), 100);
    assert_eq!(first_page["has_more"].as_bool(), Some(true));
    assert_eq!(first_page["complete_through_revision"].as_i64(), Some(0));
    let secondary = first_page["next_after_message_id"]
        .as_str()
        .expect("secondary cursor");
    let (status, second_page) = get(
        server.address,
        &format!(
            "/v1/channels/{remote_channel_id}/retirements?after_revision=1&after_message_id={secondary}"
        ),
        Some(&admin),
    );
    assert_eq!(status, 200, "{second_page}");
    assert_eq!(
        second_page["records"].as_array().unwrap().len(),
        RETIRED - 100
    );
    assert_eq!(second_page["has_more"].as_bool(), Some(false));
    assert_eq!(second_page["next_after_message_id"], Value::Null);
    assert_eq!(second_page["complete_through_revision"].as_i64(), Some(1));

    let fresh_id = publish_status(
        &server,
        &admin,
        &remote_channel_id,
        &session,
        generation,
        "legitimate new message after a large trim",
    );

    // Reconnect: the barrier stays closed across the split group and every
    // retired copy is cleared before ingest resumes.
    let daemon = start_daemon(home.path());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let value = ok(home.path(), &["sync", "status", "--json"]);
        let channel = &value["data"]["channels"][0];
        if channel["retirement_applied_revision"].as_i64().unwrap_or(0) >= 1
            && channel["retention_revision"].as_i64().unwrap_or(0) >= 1
        {
            break;
        }
        if Instant::now() >= deadline {
            let (applied, retention, cleared): (i64, i64, i64) = journal(home.path())
                .query_row(
                    "SELECT c.retirement_applied_revision, c.retention_revision,
                            (SELECT COUNT(*) FROM messages WHERE eviction_reason = 'server_retirement')
                     FROM channels c WHERE c.name = 'remote'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("diagnostics");
            let log = std::fs::read_to_string(home.path().join("daemon.log")).unwrap_or_default();
            panic!(
                "the large retirement feed did not apply: status={value} journal=(applied={applied}, retention={retention}, cleared={cleared}) log={log}"
            );
        }
        sleep(Duration::from_millis(50));
    }
    wait_lag_zero(home.path(), Duration::from_secs(60));

    let database = journal(home.path());
    for message_id in &retired_ids {
        let (subject, body, evicted, reason): (String, String, Option<String>, Option<String>) =
            database
                .query_row(
                    "SELECT subject, body, evicted_at, eviction_reason
                     FROM messages WHERE message_id = ?1",
                    rusqlite::params![message_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("retired row");
        assert_eq!(subject, "", "the retired subject is cleared");
        assert_eq!(body, "", "the retired body is cleared");
        assert!(evicted.is_some(), "the retired row is a placeholder");
        assert_eq!(reason.as_deref(), Some("server_retirement"));
    }
    let cleared: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE eviction_reason = 'server_retirement'",
            [],
            |row| row.get(0),
        )
        .expect("cleared count");
    assert_eq!(cleared, RETIRED as i64, "every retired copy is cleared");

    // The legitimate message is delivered once and ingest resumed.
    let (fresh_body, fresh_evicted): (String, Option<String>) = database
        .query_row(
            "SELECT body, evicted_at FROM messages WHERE message_id = ?1",
            rusqlite::params![fresh_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("fresh row");
    assert_eq!(fresh_body, "legitimate new message after a large trim");
    assert_eq!(fresh_evicted, None);
    let copies: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE body = 'legitimate new message after a large trim'",
            [],
            |row| row.get(0),
        )
        .expect("copies");
    assert_eq!(copies, 1, "exactly-once delivery");
    let (state, last_seq): (String, i64) = database
        .query_row(
            "SELECT s.state, s.last_seq FROM sync_cursors s
             JOIN channels c ON c.channel_id = s.channel_id WHERE c.name = 'remote'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("cursor");
    assert_eq!(state, "idle");
    assert!(
        last_seq > RETIRED as i64,
        "the cursor advanced past the new message"
    );

    let status = ok(home.path(), &["sync", "status", "--json"]);
    let channel = &status["data"]["channels"][0];
    assert!(
        channel["retired_threads"].as_i64().unwrap_or(0) >= 100,
        "the device applied the whole large group: {status}"
    );
    assert!(!status.to_string().contains("retired body"));
    assert!(!status.to_string().contains("legitimate new message"));

    stop_daemon(home.path(), daemon);
    let _ = server.stop_gracefully();
}
