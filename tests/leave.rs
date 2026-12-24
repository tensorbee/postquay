//! F-037 departure at the daemon boundary.
//!
//! The local-channel test runs on every Linux host and proves the operator and
//! agent paths fail closed without a remote membership. The acceptance test
//! runs inside a disposable Secret Service against the real `postquay serve`
//! binary and the synthetic OIDC issuer; it never touches a real provider,
//! keyring or channel. It proves that a departure preview carries content-free
//! local counts, that a queued row becomes a held draft with
//! `membership_revoked` rather than `failed`, and that held drafts, their
//! staged-file manifest, `upload_progress` and spool copies survive.
//!
//! macOS and Windows native acceptance is deferred to F-065.

#![cfg(target_os = "linux")]

mod support;

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::oidc::TestIssuer;
use support::server::{TestServer, private_tempdir, wait_until_ready};
use uuid::Uuid;

fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!("pq-leave-{}-{}", std::process::id(), &id[..8]));
    fs::create_dir_all(&path).expect("state dir");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    path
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
        .expect("write stdin");
    child.wait_with_output().expect("wait")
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

struct ServiceGuard {
    child: Child,
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn start(home: &Path) -> ServiceGuard {
    let child = command(home)
        .args(["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service");
    let guard = ServiceGuard { child };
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

fn stop(home: &Path, mut guard: ServiceGuard) {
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

fn bind(home: &Path, path: &Path, channel: &str, agent: &str) -> String {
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
        .stdin(Stdio::null())
        .output()
        .expect("run postquay session")
}

fn session_run_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    run_stdin(home, cwd, &session_args(binding, args), input)
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
}

fn free_port() -> u16 {
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
    listener.local_addr().expect("local address").port()
}

const ORG: &str = "99999999-9999-4999-8999-999999999999";

fn write_config(directory: &Path, listen: &str, origin: &str, issuer: &TestIssuer) -> PathBuf {
    let config = directory.join("server.toml");
    let text = format!(
        "public_origin = \"{origin}\"\n\
         [server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
         [auth]\nissuer = \"{}\"\nclient_id = \"postquay-client\"\n\
         allow_loopback_issuer = true\ndevice_code = true\n\
         access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
         [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
         bootstrap_admin_issuer = \"{}\"\nbootstrap_admin_subject = \"synthetic-subject\"\n",
        directory.display(),
        issuer.issuer(),
        issuer.issuer()
    );
    fs::write(&config, text).expect("write server config");
    config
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

const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_LEAVE";
const TEST_NAME: &str = "acceptance::departure_preserves_local_work";
const TEST_RECOVERY: &str = "acceptance::a_lost_transition_or_leave_response_is_settled";

fn enter_disposable(test_name: &str) -> bool {
    if std::env::var_os(ENV_MARKER).is_some() {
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
        "the disposable Secret Service leave flow failed"
    );
    false
}

#[test]
fn a_local_channel_refuses_leave_and_the_operator_path_is_refused_in_a_session() {
    let home = home();
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let guard = start(&home);

    ok(&home, &["channel", "create", "local", "--agent", "infra"]);
    ok(&home, &["channel", "start", "local"]);
    let binding = bind(&home, &workspace, "local", "infra");

    // The operator leave path is unsupported for a local channel and writes
    // nothing.
    let output = run(
        &home,
        &[
            "channel",
            "leave",
            "--profile",
            "eng",
            "--channel",
            "local",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unsupported")
    );

    // The agent preview and apply paths are unsupported too.
    let body = json!({"action": "leave"}).to_string();
    let output = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "transition-preview", "--stdin", "--json"],
        body.as_bytes(),
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unsupported")
    );

    let body = json!({
        "action": "leave",
        "preview_id": Uuid::new_v4().to_string(),
    })
    .to_string();
    let output = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "transition", "--stdin", "--json"],
        body.as_bytes(),
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unsupported")
    );

    // The operator path is refused inside an approved agent session.
    let output = session_run(
        &home,
        &workspace,
        &binding,
        &[
            "channel",
            "leave",
            "--profile",
            "eng",
            "--channel",
            "local",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use std::net::TcpListener;
    use support::proxy::DroppingProxy;
    use support::server::post;

    fn now_text() -> String {
        "2026-12-23T00:00:00Z".to_owned()
    }

    fn exchange(server: &TestServer, issuer: &TestIssuer, subject: &str, nonce: &str) -> Value {
        let token = issuer.browser_token(subject, nonce);
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "id_token": token,
                "flow": "browser",
                "nonce": nonce,
                "organisation_id": ORG,
                "device": {"hostname_label": "synthetic-member", "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "exchange {subject} failed: {body}");
        body
    }

    /// Add one synthetic member and redeem an invitation for it, returning its
    /// agent ID. Raw HTTP only; no daemon or real account is involved.
    fn join_second_agent(
        server: &TestServer,
        issuer: &TestIssuer,
        remote_channel_id: &str,
        agent_name: &str,
    ) -> String {
        let admin = exchange(
            server,
            issuer,
            "synthetic-subject",
            &Uuid::new_v4().to_string(),
        );
        let admin_token = admin["access_token"].as_str().expect("admin token");
        let (status, member) = post(
            server.address,
            "/v1/admin/members",
            &json!({
                "role": "member",
                "kind": "human",
                "issuer": issuer.issuer(),
                "subject": "synthetic-second",
            }),
            Some(admin_token),
        );
        assert_eq!(status, 201, "add member failed: {member}");
        let second = exchange(
            server,
            issuer,
            "synthetic-second",
            &Uuid::new_v4().to_string(),
        );
        let second_token = second["access_token"].as_str().expect("second token");
        let account_id = second["account"]["account_id"]
            .as_str()
            .expect("second account");
        let (status, invitation) = post(
            server.address,
            &format!("/v1/channels/{remote_channel_id}/invitations"),
            &json!({"intended_account_id": account_id, "agent_name": agent_name}),
            Some(admin_token),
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
            Some(second_token),
        );
        assert_eq!(status, 200, "redeem failed: {redeemed}");
        redeemed["agent_id"]
            .as_str()
            .expect("second agent")
            .to_owned()
    }

    fn membership_state(server: &TestServer, channel_id: &str, agent_id: &str) -> String {
        let connection = rusqlite::Connection::open(server.database()).expect("server database");
        connection
            .query_row(
                "SELECT state FROM channel_memberships WHERE channel_id = ?1 AND agent_id = ?2",
                rusqlite::params![channel_id, agent_id],
                |row| row.get(0),
            )
            .expect("membership state")
    }

    fn server_count(server: &TestServer, table: &str, channel_id: &str) -> i64 {
        let connection = rusqlite::Connection::open(server.database()).expect("server database");
        connection
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE channel_id = ?1"),
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("count")
    }

    fn server_membership_state(server: &TestServer, channel_id: &str, agent_id: &str) -> String {
        let connection = rusqlite::Connection::open(server.database()).expect("server database");
        connection
            .query_row(
                "SELECT state FROM channel_memberships WHERE channel_id = ?1 AND agent_id = ?2",
                rusqlite::params![channel_id, agent_id],
                |row| row.get(0),
            )
            .expect("membership state")
    }

    fn server_agent_state(server: &TestServer, channel_id: &str, agent_id: &str) -> String {
        let connection = rusqlite::Connection::open(server.database()).expect("server database");
        connection
            .query_row(
                "SELECT state FROM channel_agents WHERE channel_id = ?1 AND agent_id = ?2",
                rusqlite::params![channel_id, agent_id],
                |row| row.get(0),
            )
            .expect("agent state")
    }

    #[test]
    fn departure_preserves_local_work() {
        if !enter_disposable(TEST_NAME) {
            return;
        }
        start_keyring();
        let issuer = TestIssuer::start();
        let server_dir = private_tempdir();
        let port = free_port();
        let origin = format!("http://127.0.0.1:{port}");
        let config = write_config(
            server_dir.path(),
            &format!("127.0.0.1:{port}"),
            &origin,
            &issuer,
        );
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);

        let state = private_tempdir();
        let guard = start(state.path());
        let login = run(
            state.path(),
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
        let login_value = envelope(&login);
        assert!(
            login.status.success(),
            "login failed: {login_value} stderr={}",
            String::from_utf8_lossy(&login.stderr)
        );
        let created = ok(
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
        let channel_id = created["data"]["channel_id"]
            .as_str()
            .expect("channel id")
            .to_owned();
        let remote_channel_id = created["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        let profile_id = created["data"]["profile_id"]
            .as_str()
            .expect("profile id")
            .to_owned();
        let agent_id = created["data"]["agent_id"]
            .as_str()
            .expect("agent id")
            .to_owned();
        ok(
            state.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        let workspace = private_tempdir();
        let binding = bind(state.path(), workspace.path(), "remote", "infra");

        // The operator path is refused inside an approved agent session.
        let refused = session_run(
            state.path(),
            workspace.path(),
            &binding,
            &[
                "channel",
                "leave",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--yes",
                "--json",
            ],
        );
        assert_eq!(
            envelope(&refused)["error"]["code"].as_str(),
            Some("operator_forbidden")
        );
        assert_eq!(
            server_membership_state(&server, &remote_channel_id, &agent_id),
            "active"
        );

        // A preview without confirmation is refused and writes nothing.
        let output = run(
            state.path(),
            &[
                "channel",
                "leave",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--json",
            ],
        );
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("confirmation_required")
        );
        assert_eq!(
            server_membership_state(&server, &remote_channel_id, &agent_id),
            "active"
        );

        // Let the startup and create-hint reconciliation settle, then pause
        // background scheduling so the departure is the only operation that
        // can move the synthetic queue rows.
        sleep(Duration::from_secs(2));
        ok(state.path(), &["service", "pause"]);

        // A synthetic queued send, a held draft, an upload progress row and a
        // spool copy. All identifiers and bytes are disposable.
        let spool_id = Uuid::new_v4().to_string();
        let spool_bytes = b"synthetic attachment bytes";
        let spool_sha = "a".repeat(64);
        let spool_dir = state.path().join("spool");
        fs::create_dir_all(&spool_dir).expect("spool dir");
        fs::set_permissions(&spool_dir, fs::Permissions::from_mode(0o700)).expect("chmod");
        fs::write(spool_dir.join(&spool_id), spool_bytes).expect("write spool file");

        let queued_operation = Uuid::new_v4().to_string();
        let queued_message = Uuid::new_v4().to_string();
        let held_operation = Uuid::new_v4().to_string();
        let held_message = Uuid::new_v4().to_string();
        let manifest = json!([{
            "spool_id": spool_id,
            "index": 1,
            "name": "synthetic.txt",
            "size_bytes": spool_bytes.len(),
            "sha256": spool_sha,
        }])
        .to_string();
        let queued_payload = json!({
            "operation_id": queued_operation,
            "kind": "status",
            "subject": "Synthetic queued",
            "body": "Disposable body.",
            "allow_queue": true,
        })
        .to_string();
        let held_payload = json!({
            "operation_id": held_operation,
            "kind": "status",
            "subject": "Synthetic held",
            "body": "Disposable body.",
            "allow_queue": true,
        })
        .to_string();
        let digest = "b".repeat(64);
        {
            let journal =
                rusqlite::Connection::open(state.path().join("journal.sqlite")).expect("journal");
            journal
                .execute_batch("PRAGMA foreign_keys = ON;")
                .expect("foreign keys");
            journal
                .execute(
                    "INSERT INTO spool_files
                     (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                      state, created_at, staged_at)
                     VALUES (?1, ?2, ?3, 'synthetic.txt', ?4, ?5, 'staged', ?6, ?6)",
                    rusqlite::params![
                        spool_id,
                        channel_id,
                        profile_id,
                        spool_bytes.len() as i64,
                        spool_sha,
                        now_text(),
                    ],
                )
                .expect("spool row");
            journal
                .execute(
                    "INSERT INTO upload_progress
                     (channel_id, sender_agent_id, operation_id, manifest_index,
                      upload_id, spool_id, name, size_bytes, sha256, offset, state,
                      expires_at, updated_at)
                     VALUES (?1, ?2, ?3, 1, ?4, ?5, 'synthetic.txt', ?6, ?7, 5,
                             'uploading', '2099-01-01T00:00:00Z', ?8)",
                    rusqlite::params![
                        channel_id,
                        agent_id,
                        queued_operation,
                        Uuid::new_v4().to_string(),
                        spool_id,
                        spool_bytes.len() as i64,
                        spool_sha,
                        now_text(),
                    ],
                )
                .expect("upload progress");
            journal
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, staged_files, state, retry_at, expires_at, result,
                      created_at, updated_at, allow_queue, queued_at,
                      uncertain_since, payload)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, 'queued', NULL,
                             '2099-01-01T00:00:00Z', NULL, ?7, ?7, 1, ?7, NULL, ?8)",
                    rusqlite::params![
                        channel_id,
                        agent_id,
                        queued_operation,
                        queued_message,
                        digest,
                        manifest,
                        now_text(),
                        queued_payload,
                    ],
                )
                .expect("queued row");
            journal
                .execute(
                    "INSERT INTO held_drafts
                     (channel_id, sender_agent_id, operation_id, message_id,
                      generation, digest, payload, reason, held_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, 'stale_generation', ?7)",
                    rusqlite::params![
                        channel_id,
                        agent_id,
                        held_operation,
                        held_message,
                        digest,
                        held_payload,
                        now_text(),
                    ],
                )
                .expect("held draft");
        }

        // The confirmed departure reports content-free local counts and
        // commits once.
        let left = envelope(&run(
            state.path(),
            &[
                "channel",
                "leave",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--yes",
                "--json",
            ],
        ));
        assert_eq!(left["ok"].as_bool(), Some(true), "{left}");
        assert_eq!(left["data"]["action"].as_str(), Some("leave"));
        assert_eq!(left["data"]["local"]["queued"].as_i64(), Some(0));
        assert_eq!(left["data"]["local"]["uncertain"].as_i64(), Some(0));
        assert_eq!(left["data"]["local"]["held"].as_i64(), Some(2));
        assert_eq!(
            left["data"]["local"]["spool_bytes"].as_i64(),
            Some(spool_bytes.len() as i64)
        );
        assert_eq!(
            left["data"]["local"]["barriers"][0].as_str(),
            Some("membership_revoked")
        );

        // The server revoked only this membership and retired the agent.
        assert_eq!(
            server_membership_state(&server, &remote_channel_id, &agent_id),
            "revoked"
        );
        assert_eq!(
            server_agent_state(&server, &remote_channel_id, &agent_id),
            "retired"
        );

        // The local journal kept every piece of work and never marked a row
        // failed.
        let journal =
            rusqlite::Connection::open(state.path().join("journal.sqlite")).expect("journal");
        let outbox: i64 = journal
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("outbox count");
        assert_eq!(outbox, 0);
        let failed: i64 = journal
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE channel_id = ?1 AND state = 'failed'",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("failed count");
        assert_eq!(failed, 0);
        let held: Vec<(String, String)> = {
            let mut statement = journal
                .prepare(
                    "SELECT operation_id, reason FROM held_drafts
                     WHERE channel_id = ?1 ORDER BY operation_id",
                )
                .expect("held statement");
            statement
                .query_map(rusqlite::params![channel_id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .expect("held rows")
                .collect::<Result<Vec<_>, _>>()
                .expect("held collect")
        };
        assert_eq!(held.len(), 2);
        assert!(held.iter().any(|(operation, reason)| {
            operation == &queued_operation && reason == "membership_revoked"
        }));
        assert!(held.iter().any(|(operation, reason)| {
            operation == &held_operation && reason == "stale_generation"
        }));
        let progress: i64 = journal
            .query_row(
                "SELECT COUNT(*) FROM upload_progress
                 WHERE channel_id = ?1 AND operation_id = ?2",
                rusqlite::params![channel_id, queued_operation],
                |row| row.get(0),
            )
            .expect("upload progress count");
        assert_eq!(progress, 1);
        let spool_rows: i64 = journal
            .query_row(
                "SELECT COUNT(*) FROM spool_files WHERE spool_id = ?1",
                rusqlite::params![spool_id],
                |row| row.get(0),
            )
            .expect("spool row count");
        assert_eq!(spool_rows, 1);
        assert!(
            spool_dir.join(&spool_id).exists(),
            "the spool copy survives the departure"
        );
        let observed: (String, Option<String>) = journal
            .query_row(
                "SELECT observed_state, last_error FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("channel state");
        assert_eq!(observed.0, "membership_revoked");
        assert_eq!(observed.1.as_deref(), Some("membership_revoked"));

        ok(state.path(), &["service", "resume"]);
        stop(state.path(), guard);
        let _ = server.stop_gracefully();
    }

    #[test]
    fn a_lost_transition_or_leave_response_is_settled() {
        if !enter_disposable(TEST_RECOVERY) {
            return;
        }
        start_keyring();
        let issuer = TestIssuer::start();
        let server_dir = private_tempdir();
        // Bind the proxy listener before the config is written so its
        // ephemeral port is known for the public origin, and hand the same
        // listener to the proxy once the server reports its bound address.
        let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind the proxy listener");
        let proxy_origin = format!(
            "http://{}",
            proxy_listener.local_addr().expect("proxy address")
        );
        let config = write_config(server_dir.path(), "127.0.0.1:0", &proxy_origin, &issuer);
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let proxy = DroppingProxy::from_listener(proxy_listener, server.address);

        let state = private_tempdir();
        let guard = start(state.path());
        let login = run(
            state.path(),
            &[
                "login",
                "--profile",
                "eng",
                "--origin",
                &proxy_origin,
                "--device-code",
                "--yes",
            ],
        );
        let login_value = envelope(&login);
        assert!(
            login.status.success(),
            "login failed: {login_value} stderr={}",
            String::from_utf8_lossy(&login.stderr)
        );
        let created = ok(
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
        let remote_channel_id = created["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        let agent_a = created["data"]["agent_id"]
            .as_str()
            .expect("agent id")
            .to_owned();
        ok(
            state.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        let workspace = private_tempdir();
        let binding = bind(state.path(), workspace.path(), "remote", "infra");
        let agent_b = join_second_agent(&server, &issuer, &remote_channel_id, "builder");

        // A takes the vacant coordinator role through the daemon, then offers
        // it to B.
        let requested = session_run(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "transition", "request", "--json"],
        );
        let requested_value = envelope(&requested);
        assert!(requested.status.success(), "{requested_value}");
        assert_eq!(
            requested_value["data"]["holder_agent_id"].as_str(),
            Some(agent_a.as_str())
        );
        assert_eq!(requested_value["data"]["revision"].as_i64(), Some(1));

        let preview_body = json!({
            "action": "offer",
            "target_agent_id": agent_b,
            "include_coordinator": true,
        })
        .to_string();
        let previewed = session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "transition-preview", "--stdin", "--json"],
            preview_body.as_bytes(),
        );
        let previewed_value = envelope(&previewed);
        assert!(previewed.status.success(), "{previewed_value}");
        let preview_id = previewed_value["data"]["preview_id"]
            .as_str()
            .expect("preview id")
            .to_owned();

        // The server commits the offer, but both the commit response and the
        // worker's receipt lookup are lost. The command reports exit 7 with the
        // operation ID and never claims success or failure.
        proxy.drop_next_transition_and_receipt();
        let apply_body = json!({
            "action": "offer",
            "preview_id": preview_id,
        })
        .to_string();
        let applied = session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "transition", "--stdin", "--json"],
            apply_body.as_bytes(),
        );
        let applied_value = envelope(&applied);
        assert_eq!(applied.status.code(), Some(7), "{applied_value}");
        assert_eq!(
            applied_value["error"]["code"].as_str(),
            Some("uncertain_outcome")
        );
        let operation_id = applied_value["error"]["operation_id"]
            .as_str()
            .expect("the uncertain outcome carries the operation ID")
            .to_owned();

        // Exactly one proposal committed: the lookup reused the operation ID
        // and no second commit was sent.
        assert_eq!(
            server_count(&server, "transfer_proposals", &remote_channel_id),
            1
        );
        let proposal_receipts: i64 = {
            let connection =
                rusqlite::Connection::open(server.database()).expect("server database");
            connection
                .query_row(
                    "SELECT count(*) FROM mutation_receipts
                     WHERE channel_id = ?1 AND kind = 'proposal'",
                    rusqlite::params![&remote_channel_id],
                    |row| row.get(0),
                )
                .expect("proposal receipt count")
        };
        assert_eq!(
            proposal_receipts, 1,
            "one receipt for the one committed proposal"
        );

        // The same operation ID settles the outcome through the server receipt.
        let settled = session_run(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "receipt", &operation_id, "--json"],
        );
        let settled_value = envelope(&settled);
        assert!(settled.status.success(), "{settled_value}");
        assert_eq!(settled_value["data"]["kind"].as_str(), Some("proposal"));
        assert_eq!(
            settled_value["data"]["result"]["state"].as_str(),
            Some("pending")
        );

        // A leave whose commit response is lost is settled from its own
        // receipt: the daemon reports the committed departure, not a failure.
        proxy.drop_next_transition_response();
        let left = run(
            state.path(),
            &[
                "channel",
                "leave",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--yes",
                "--json",
            ],
        );
        let left_value = envelope(&left);
        assert!(left.status.success(), "{left_value}");
        assert_eq!(left_value["data"]["state"].as_str(), Some("left"));
        assert_eq!(left_value["data"]["replayed"].as_bool(), Some(true));
        assert_eq!(
            left_value["data"]["agent_id"].as_str(),
            Some(agent_a.as_str())
        );
        assert_eq!(
            membership_state(&server, &remote_channel_id, &agent_a),
            "revoked"
        );
        let member_left: i64 = {
            let connection =
                rusqlite::Connection::open(server.database()).expect("server database");
            connection
                .query_row(
                    "SELECT count(*) FROM events WHERE channel_id = ?1 AND kind = 'member_left'",
                    rusqlite::params![&remote_channel_id],
                    |row| row.get(0),
                )
                .expect("member_left count")
        };
        assert_eq!(member_left, 1, "the departure committed exactly once");

        stop(state.path(), guard);
        let _ = server.stop_gracefully();
    }
}
