//! F-033 exclusive work claims at the daemon boundary.
//!
//! The local-channel test runs on every platform and proves the daemon fails
//! closed rather than simulating a lease. The remote acceptance test runs only
//! inside a disposable Secret Service against the real `postquay serve` binary
//! and one-use invites; it never touches a real provider, keyring or
//! channel. macOS and Windows native acceptance is deferred to F-065.

mod support;
use support::agent::scratch;

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let path = scratch::dir(format!("pq-claims-{}-{}", std::process::id(), &id[..8]));
    fs::create_dir_all(&path).expect("state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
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
        .or_else(|error| match error.kind() {
            // The command refused its arguments without reading its input.
            std::io::ErrorKind::BrokenPipe => Ok(()),
            _ => Err(error),
        })
        .expect("write stdin");
    child.wait_with_output().expect("wait for postquay")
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

fn stop(home: &Path, mut guard: ServiceGuard) {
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

#[cfg(target_os = "linux")]
fn kill(mut guard: ServiceGuard) {
    let _ = guard.child.kill();
    let _ = guard.child.wait();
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

fn session_run_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    run_stdin(home, cwd, &session_args(binding, args), input)
}

fn claim_payload(operation_id: &str) -> Vec<u8> {
    json!({"operation_id": operation_id})
        .to_string()
        .into_bytes()
}

fn journal_count(home: &Path, table: &str) -> i64 {
    let connection = rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
    connection
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count")
}

#[cfg(target_os = "linux")]
fn lease_state(home: &Path, lease_id: &str) -> String {
    let connection = rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
    connection
        .query_row(
            "SELECT state FROM claim_leases WHERE lease_id = ?1",
            [lease_id],
            |row| row.get(0),
        )
        .expect("lease state")
}

#[cfg(target_os = "linux")]
fn effect_phase(home: &Path, effect_id: &str) -> String {
    let connection = rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
    connection
        .query_row(
            "SELECT phase FROM claim_effect_intents WHERE effect_id = ?1",
            [effect_id],
            |row| row.get(0),
        )
        .expect("effect phase")
}

#[test]
fn a_local_channel_refuses_every_lease_command_and_writes_nothing() {
    let home = home();
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let guard = start(&home);

    ok(&home, &["channel", "create", "local", "--agent", "infra"]);
    ok(&home, &["channel", "start", "local"]);
    let binding = bind(&home, &workspace, "local", "infra");
    let message_id = Uuid::new_v4().to_string();
    let lease_id = Uuid::new_v4().to_string();
    let effect_id = Uuid::new_v4().to_string();
    let operation_id = Uuid::new_v4().to_string();

    let claim = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "claim", &message_id, "--json"],
        &claim_payload(&operation_id),
    );
    assert_eq!(claim.status.code(), Some(2));
    assert_eq!(
        envelope(&claim)["error"]["code"].as_str(),
        Some("unsupported")
    );

    let renew = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "renew", &lease_id, "--json"],
        &claim_payload(&operation_id),
    );
    assert_eq!(renew.status.code(), Some(2));
    assert_eq!(
        envelope(&renew)["error"]["code"].as_str(),
        Some("unsupported")
    );

    let release = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "release", &lease_id, "--json"],
        &claim_payload(&operation_id),
    );
    assert_eq!(release.status.code(), Some(2));
    assert_eq!(
        envelope(&release)["error"]["code"].as_str(),
        Some("unsupported")
    );

    let record = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "effect", "record", "--stdin", "--json"],
        &json!({
            "operation_id": operation_id,
            "lease_id": lease_id,
            "effect_id": effect_id,
            "effect_ref": "synthetic-run-1",
            "phase": "intent",
        })
        .to_string()
        .into_bytes(),
    );
    assert_eq!(record.status.code(), Some(2));
    assert_eq!(
        envelope(&record)["error"]["code"].as_str(),
        Some("unsupported")
    );

    let resolve = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "effect", "resolve", "--stdin", "--json"],
        &json!({
            "operation_id": operation_id,
            "effect_id": effect_id,
            "resolution": "not_started",
        })
        .to_string()
        .into_bytes(),
    );
    assert_eq!(resolve.status.code(), Some(2));
    assert_eq!(
        envelope(&resolve)["error"]["code"].as_str(),
        Some("unsupported")
    );

    assert_eq!(journal_count(&home, "claim_leases"), 0);
    assert_eq!(journal_count(&home, "claim_effect_intents"), 0);

    stop(&home, guard);
    let _ = fs::remove_dir_all(&home);
}

#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use support::server::{
        TestServer, get, invite, invite_link, post, private_tempdir, wait_until_ready,
    };

    const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_CLAIMS";
    const ORG: &str = "55555555-5555-4555-8555-555555555555";
    const TEST_NAME: &str = "acceptance::claim_renew_release_and_uncertain_effect_across_a_restart";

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
        assert!(
            status.success(),
            "the disposable Secret Service claim flow failed"
        );
        false
    }

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).expect("create directory");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
    }

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
        listener.local_addr().expect("local address").port()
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
                "subject": "deploy",
                "body": "Synthetic claim exercise.",
            }),
            Some(token),
        );
        assert_eq!(status, 201, "publish failed: {published}");
        message_id
    }

    fn inbox_count(home: &Path) -> i64 {
        let connection =
            rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
        connection
            .query_row(
                "SELECT count(*) FROM messages m JOIN channels c ON c.channel_id = m.channel_id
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

    fn claim(home: &Path, workspace: &Path, binding: &str, message_id: &str) -> (Output, Value) {
        let output = session_run_stdin(
            home,
            workspace,
            binding,
            &["agent", "claim", message_id, "--json"],
            &claim_payload(&Uuid::new_v4().to_string()),
        );
        let value = envelope(&output);
        (output, value)
    }

    #[test]
    fn claim_renew_release_and_uncertain_effect_across_a_restart() {
        if !enter_disposable() {
            return;
        }
        start_keyring();
        let server_dir = private_tempdir();
        let port = free_port();
        let origin = format!("http://127.0.0.1:{port}");
        let config = write_config(server_dir.path(), &format!("127.0.0.1:{port}"), &origin);
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);

        let state = private_tempdir();
        let guard = start(state.path());
        let login = run(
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
        let login_value = envelope(&login);
        assert!(
            login.status.success(),
            "login failed: {login_value} stderr={}",
            String::from_utf8_lossy(&login.stderr)
        );
        let channel = ok(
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
        let remote_channel_id = channel["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        let infra_agent_id = channel["data"]["agent_id"]
            .as_str()
            .expect("infra agent id")
            .to_owned();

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
        let message_id = publish(
            &server,
            &b_token,
            &remote_channel_id,
            &b_session,
            generation,
        );

        ok(
            state.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        wait_until(Duration::from_secs(20), "one inbox row", || {
            inbox_count(state.path()) == 1
        });

        let workspace = private_tempdir();
        let binding = bind(state.path(), workspace.path(), "remote", "infra");

        let (output, granted) = claim(state.path(), workspace.path(), &binding, &message_id);
        assert!(
            output.status.success(),
            "claim failed: {granted} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(granted["data"]["fencing"].as_i64(), Some(1));
        assert_eq!(
            granted["data"]["holder_agent_id"].as_str(),
            Some(infra_agent_id.as_str()),
            "the holder is the claiming agent"
        );
        // Without --stdin the CLI mints an operation ID and the daemon echoes
        // it (F-049).
        assert!(
            Uuid::parse_str(
                granted["data"]["operation_id"]
                    .as_str()
                    .expect("echoed operation id")
            )
            .is_ok(),
            "claim echoes a minted operation_id: {granted}"
        );
        let lease_id = granted["data"]["lease_id"]
            .as_str()
            .expect("lease id")
            .to_owned();
        assert_eq!(lease_state(state.path(), &lease_id), "active");

        let renew_operation = Uuid::new_v4().to_string();
        let renewed = envelope(&session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "renew", &lease_id, "--stdin", "--json"],
            &claim_payload(&renew_operation),
        ));
        assert_eq!(renewed["ok"].as_bool(), Some(true), "{renewed}");
        assert!(renewed["data"]["expires_at"].as_str().is_some());
        assert_eq!(
            renewed["data"]["operation_id"].as_str(),
            Some(renew_operation.as_str()),
            "renew echoes the supplied operation_id"
        );

        // The holder can reply under its claim.
        let under_claim = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": message_id,
            "kind": "status",
            "body": "synthetic progress",
            "lease_id": lease_id,
            "fencing": granted["data"]["fencing"],
        });
        let replied = envelope(&session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "reply", "--stdin", "--json"],
            under_claim.to_string().as_bytes(),
        ));
        assert_eq!(replied["ok"].as_bool(), Some(true), "{replied}");

        let release_operation = Uuid::new_v4().to_string();
        let released = envelope(&session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "release", &lease_id, "--stdin", "--json"],
            &claim_payload(&release_operation),
        ));
        assert_eq!(released["ok"].as_bool(), Some(true), "{released}");
        assert_eq!(released["data"]["state"].as_str(), Some("released"));
        assert_eq!(
            released["data"]["operation_id"].as_str(),
            Some(release_operation.as_str()),
            "release echoes the supplied operation_id"
        );
        assert_eq!(lease_state(state.path(), &lease_id), "released");

        // A lease that never existed answers not_found without a local write.
        let absent = envelope(&session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "renew", &Uuid::new_v4().to_string(), "--json"],
            &[],
        ));
        assert_eq!(absent["error"]["code"].as_str(), Some("not_found"));
        assert_eq!(absent["error"]["retryable"].as_bool(), Some(false));

        let (output, second) = claim(state.path(), workspace.path(), &binding, &message_id);
        assert!(output.status.success(), "second claim failed: {second}");
        assert_eq!(second["data"]["fencing"].as_i64(), Some(2));
        let second_lease = second["data"]["lease_id"]
            .as_str()
            .expect("second lease")
            .to_owned();

        // Record an external effect and interrupt it by killing the daemon.
        let effect_id = Uuid::new_v4().to_string();
        for phase in ["intent", "started"] {
            let output = session_run_stdin(
                state.path(),
                workspace.path(),
                &binding,
                &["agent", "effect", "record", "--stdin", "--json"],
                &json!({
                    "operation_id": Uuid::new_v4().to_string(),
                    "lease_id": second_lease,
                    "effect_id": effect_id,
                    "effect_ref": "synthetic-run-1",
                    "phase": phase,
                })
                .to_string()
                .into_bytes(),
            );
            let value = envelope(&output);
            assert!(output.status.success(), "effect {phase} failed: {value}");
            assert_eq!(value["data"]["phase"].as_str(), Some(phase));
        }
        assert_eq!(effect_phase(state.path(), &effect_id), "started");

        kill(guard);
        let guard = start(state.path());
        // The next start promotes the interrupted effect and reports it.
        wait_until(Duration::from_secs(15), "uncertain effect", || {
            effect_phase(state.path(), &effect_id) == "uncertain"
        });

        // Release the renewed lease; the unresolved effect keeps the work on
        // hold even with no active claim.
        let released = envelope(&session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "release", &second_lease, "--json"],
            &claim_payload(&Uuid::new_v4().to_string()),
        ));
        assert_eq!(released["ok"].as_bool(), Some(true), "{released}");

        let (output, blocked) = claim(state.path(), workspace.path(), &binding, &message_id);
        assert_eq!(output.status.code(), Some(6), "{blocked}");
        assert_eq!(
            blocked["error"]["code"].as_str(),
            Some("effect_uncertain"),
            "{blocked}"
        );

        // Another computer of an administrator, which did not record the effect,
        // resolves it. Then a fresh claim succeeds with a higher fencing number.
        rusqlite::Connection::open(state.path().join("journal.sqlite"))
            .expect("journal")
            .execute(
                "DELETE FROM claim_effect_intents WHERE effect_id = ?1",
                [&effect_id],
            )
            .expect("forget the effect");
        let deadline = Instant::now() + Duration::from_secs(60);
        let resolved = loop {
            let output = session_run_stdin(
                state.path(),
                workspace.path(),
                &binding,
                &["agent", "effect", "resolve", "--stdin", "--json"],
                &json!({
                    "operation_id": Uuid::new_v4().to_string(),
                    "effect_id": effect_id,
                    "resolution": "not_started",
                })
                .to_string()
                .into_bytes(),
            );
            let value = envelope(&output);
            if output.status.success() {
                break value;
            }
            assert!(
                Instant::now() < deadline,
                "effect resolve did not settle: {value}"
            );
            sleep(Duration::from_millis(100));
        };
        assert_eq!(resolved["data"]["resolution"].as_str(), Some("not_started"));

        let (output, third) = claim(state.path(), workspace.path(), &binding, &message_id);
        assert!(output.status.success(), "third claim failed: {third}");
        assert_eq!(third["data"]["fencing"].as_i64(), Some(3));

        stop(state.path(), guard);
        let _ = server.stop_gracefully();
    }
}
