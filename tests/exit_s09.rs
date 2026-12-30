//! S09 exit demonstration, F-052 five-host compatibility pilot.
//!
//! One real `postquay serve` binary, one-use invites and two
//! disposable homes ("requester" and "handler") share one synthetic
//! organisation and one test channel. For each of the five documented host
//! profiles the test installs the bundled skill project-locally through F-050,
//! runs two fixed POSIX shell drivers through the approved session path (the
//! same sealed capability a real host inherits on file descriptor 3), asks and
//! answers a question, completes a consented handover to the second agent, runs
//! the four refusals and records the wake mode. The codex profile also proves
//! the opt-in wake evidence: one fixed launcher, one coalesced duplicate, no
//! shell from message text and cancellation of a pending wake once the device
//! grant is revoked and the channel is stopped.
//!
//! No real coding host is launched and no model credit is spent (S9-O1): the
//! drivers are shell scripts and every message is synthetic. Antigravity and
//! OMP are recorded `blocked` in the operator runbook because they are not
//! installed on this machine, but their automated synthetic profiles still run
//! here (S9-O1, S9-R2). The test runs only inside a disposable Secret Service
//! on Linux; native macOS and Windows host acceptance is deferred to F-065.

#![cfg(target_os = "linux")]

mod support;
use support::agent::scratch;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

const ENV_MARKER: &str = "POSTQUAY_S09_EXIT_MARKER";
const TEST_NAME: &str = "acceptance::five_host_profiles_share_one_test_channel";
const ORG: &str = "77777777-7777-4777-8777-777777777770";
const CHANNEL: &str = "pilot";
const PROFILE: &str = "pilot";
const REQUESTER: &str = "requester";
const HANDLER: &str = "handler";
const HANDLER_SUBJECT: &str = "synthetic-handler-subject";
const BOOTSTRAP_SUBJECT: &str = "synthetic-subject";
const HOSTS: [&str; 5] = ["codex", "claude-code", "antigravity", "opencode", "omp"];

fn host_root(host: &str) -> &'static str {
    match host {
        "claude-code" => ".claude/skills",
        "omp" => ".omp/skills",
        _ => ".agents/skills",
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

fn run_stdin(home: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = command(home)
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
    let child = command(home)
        .args(["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service");
    let guard = ServiceGuard(child);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let value = envelope(&run(home, &["service", "status"]));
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

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
}

struct TempHome(PathBuf);

impl std::ops::Deref for TempHome {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn home(name: &str) -> TempHome {
    let id = Uuid::new_v4().to_string();
    let path = scratch::dir(format!(
        "pq-exit-s09-{name}-{}-{}",
        std::process::id(),
        &id[..8]
    ));
    private_dir(&path);
    TempHome(path)
}

fn open(home: &Path) -> rusqlite::Connection {
    support::server::open_db(home.join("journal.sqlite"))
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

/// Wait until one home's journal holds a message it was addressed.
fn wait_message(home: &Path, message_id: &str) {
    wait_until(Duration::from_secs(20), "the addressed message", || {
        open(home)
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE message_id = ?1",
                rusqlite::params![message_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false)
    });
}

fn raw_ipc(home: &Path, value: Value) -> Value {
    let mut stream = UnixStream::connect(home.join("service.sock")).expect("daemon socket");
    stream
        .write_all(value.to_string().as_bytes())
        .expect("write raw IPC request");
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("shutdown");
    let mut buffer = Vec::new();
    stream
        .read_to_end(&mut buffer)
        .expect("read raw IPC response");
    serde_json::from_slice(&buffer).expect("raw IPC envelope")
}

fn bundled(skill: &str, file: &str) -> Vec<u8> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("skills")
            .join(skill)
            .join(file),
    )
    .expect("the bundled skill source is readable")
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Every regular file under `root` as a sorted project-relative path.
fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, files: &mut Vec<String>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read a fixture directory")
            .map(|entry| entry.expect("directory entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if fs::symlink_metadata(&path)
                .expect("entry metadata")
                .is_dir()
            {
                walk(root, &path, files);
            } else {
                files.push(
                    path.strip_prefix(root)
                        .expect("entry is under the root")
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut files = Vec::new();
    walk(root, root, &mut files);
    files.sort();
    files
}

#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use rusqlite::OptionalExtension;
    use support::host::{Driver, Step, run_step};
    use support::server::{
        TestServer, get, invite, invite_link, post, private_tempdir, wait_until_ready,
    };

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
            // S9-R7: this evidence is never skipped silently. The exit flow
            // needs a disposable Secret Service to hold synthetic credentials.
            panic!("the S09 exit flow needs dbus-run-session and gnome-keyring-daemon");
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
            "the disposable Secret Service S09 exit flow failed"
        );
        false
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

    fn write_config(directory: &Path, listen: &str) -> PathBuf {
        let config = directory.join("server.toml");
        let text = format!(
            "[server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
             [auth]\n\
             access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
             [[organisations]]\nid = \"{ORG}\"\nname = \"Synthetic\"\n\
             admin = \"{BOOTSTRAP_SUBJECT}\"\n",
            directory.display(),
        );
        fs::write(&config, text).expect("write server config");
        config
    }

    fn login(home: &Path, origin: &str, person: &str) -> Value {
        let output = run(
            home,
            &[
                "connect",
                &invite_link(origin, person),
                "--profile",
                PROFILE,
                "--yes",
                "--json",
            ],
        );
        let value = envelope(&output);
        assert!(
            output.status.success(),
            "login failed: {value} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        value
    }

    fn admin_token(server: &TestServer) -> String {
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, BOOTSTRAP_SUBJECT, ORG),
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

    fn add_member(server: &TestServer, admin_token: &str, subject: &str) {
        let (status, body) = post(
            server.address,
            "/v1/admin/members",
            &json!({"role": "member", "kind": "human", "name": subject}),
            Some(admin_token),
        );
        assert_eq!(status, 201, "add member failed: {body}");
    }

    /// Add one synthetic member to the organisation and create its channel
    /// invitation. The handler home later redeems the invitation through its own
    /// daemon with `channel join`, so the membership is adopted locally.
    fn invite_member(
        server: &TestServer,
        admin_token: &str,
        channel_id: &str,
        subject: &str,
        agent_name: &str,
    ) -> String {
        add_member(server, admin_token, subject);
        let (status, exchanged) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, subject, ORG),
                "device": {"hostname_label": format!("{subject}-host"), "platform": "linux"},
            }),
            None,
        );
        assert_eq!(status, 200, "member exchange failed: {exchanged}");
        let account_id = exchanged["account"]["account_id"]
            .as_str()
            .expect("member account")
            .to_owned();
        let (status, invitation) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/invitations"),
            &json!({"intended_account_id": account_id, "agent_name": agent_name}),
            Some(admin_token),
        );
        assert_eq!(status, 201, "{invitation}");
        invitation["invite"].as_str().expect("invite").to_owned()
    }

    fn bind(home: &Path, project: &Path, agent: &str) -> String {
        let output = run(
            home,
            &[
                "bind",
                project.to_str().expect("project"),
                "--channel",
                CHANNEL,
                "--agent",
                agent,
                "--profile",
                PROFILE,
            ],
        );
        let value = envelope(&output);
        assert!(output.status.success(), "bind failed: {value}");
        value["data"]["binding"]
            .as_str()
            .expect("binding")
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

    fn handler_agent_id(home: &Path, remote_channel_id: &str) -> String {
        open(home)
            .query_row(
                "SELECT m.agent_id FROM memberships m
                 JOIN channels c ON c.channel_id = m.channel_id
                 WHERE c.remote_channel_id = ?1
                   AND m.display_name = ?2 AND m.origin = 'remote_self'",
                rusqlite::params![remote_channel_id, HANDLER],
                |row| row.get(0),
            )
            .expect("the handler membership is adopted")
    }

    fn requester_device_id(home: &Path) -> String {
        open(home)
            .query_row(
                "SELECT device_id FROM profiles WHERE name = ?1",
                rusqlite::params![PROFILE],
                |row| row.get::<_, Option<String>>(0),
            )
            .expect("the profile row")
            .expect("the signed-in profile carries its device")
    }

    fn skills_install(home: &Path, host: &str, project: &Path) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args([
                "skills",
                "install",
                "--host",
                host,
                "--project",
                project.to_str().expect("project"),
                "--json",
            ])
            .env("POSTQUAY_HOME", home)
            .stdin(Stdio::null())
            .output()
            .expect("run skills install");
        let value = envelope(&output);
        assert_eq!(
            output.status.code(),
            Some(0),
            "skills install failed for {host}: {value}"
        );
        value["data"].clone()
    }

    /// Assert the four managed files and their digests for one host root.
    fn assert_skill_install(project: &Path, host: &str, data: &Value) {
        assert_eq!(data["state"].as_str(), Some("installed"), "{host}: {data}");
        let roots = data["roots"].as_array().expect("roots");
        assert_eq!(roots.len(), 1, "{host}");
        let root = host_root(host);
        assert_eq!(roots[0]["root"].as_str(), Some(root), "{host}");
        assert_eq!(roots[0]["hosts"], json!([host]), "{host}");

        let mut expected = Vec::new();
        for skill in ["postquay", "postquay-coordinator"] {
            for file in ["SKILL.md", "agents/openai.yaml"] {
                let relative = format!("{root}/{skill}/{file}");
                expected.push(relative.clone());
                let bytes = bundled(skill, file);
                let path = project.join(&relative);
                assert_eq!(
                    fs::read(&path).expect("the installed skill file"),
                    bytes,
                    "{host} {relative}"
                );
                let recorded = roots[0]["skills"]
                    .as_array()
                    .expect("skills")
                    .iter()
                    .find(|entry| entry["skill"].as_str() == Some(skill))
                    .expect("skill entry")["files"]
                    .as_array()
                    .expect("files")
                    .iter()
                    .find(|entry| entry["path"].as_str() == Some(relative.as_str()))
                    .expect("file entry")["digest"]
                    .as_str()
                    .expect("digest");
                assert_eq!(recorded, digest(&bytes), "{host} {relative}");
            }
        }
        let mut expected_tree = Vec::new();
        for skill in ["postquay", "postquay-coordinator"] {
            for file in ["SKILL.md", "agents/openai.yaml"] {
                expected_tree.push(format!("{skill}/{file}"));
            }
        }
        expected_tree.sort();
        assert_eq!(
            tree(&project.join(root)),
            expected_tree,
            "{host} wrote exactly the four managed files"
        );
        assert!(
            !project.join(".postquay/skills.json").metadata().is_err(),
            "{host} records ownership in the project-local manifest"
        );
    }

    fn launcher_lines(log: &Path) -> Vec<String> {
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[derive(Debug)]
    struct WakeRow {
        requested: Option<String>,
        started: Option<String>,
        outcome: Option<String>,
        failure: Option<String>,
        coalesced: i64,
    }

    fn wake_row_opt(home: &Path, binding: &str, message_id: &str) -> Option<WakeRow> {
        open(home)
            .query_row(
                "SELECT wake_requested_at, session_started_at, wake_outcome,
                        failure_class, coalesced
                 FROM wake_records
                 WHERE binding_id = ?1 AND message_id = ?2",
                rusqlite::params![binding, message_id],
                |row| {
                    Ok(WakeRow {
                        requested: row.get(0)?,
                        started: row.get(1)?,
                        outcome: row.get(2)?,
                        failure: row.get(3)?,
                        coalesced: row.get(4)?,
                    })
                },
            )
            .optional()
            .expect("wake record")
    }

    fn wake_row(home: &Path, binding: &str, message_id: &str) -> WakeRow {
        wake_row_opt(home, binding, message_id).expect("wake record")
    }

    fn wake_status(home: &Path, binding: &str) -> Value {
        ok(home, &["wake", "status", "--binding", binding, "--json"])["data"]["bindings"][0].clone()
    }

    fn assert_wake_record_content_free(home: &Path, binding: &str, forbidden: &[String]) {
        let connection = open(home);
        let mut statement = connection
            .prepare(
                "SELECT channel_id, message_id, agent_id, binding_id, received_at,
                        notified_at, wake_requested_at, session_started_at, claimed_at,
                        handled_at, wake_outcome, failure_class, updated_at
                 FROM wake_records WHERE binding_id = ?1",
            )
            .expect("wake rows");
        let rows = statement
            .query_map(rusqlite::params![binding], |row| {
                let mut values = Vec::new();
                for index in 0..13 {
                    let value: Option<String> = row.get(index)?;
                    values.push(value);
                }
                Ok(values)
            })
            .expect("wake rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("wake rows");
        let text = rows
            .iter()
            .flatten()
            .flatten()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        for marker in forbidden {
            assert!(
                !text.contains(marker),
                "a wake row carries {marker:?}: {text}"
            );
        }
        for row in rows {
            let failure = row[11].as_deref();
            if let Some(class) = failure {
                assert!(
                    matches!(
                        class,
                        "launch_failed"
                            | "timeout"
                            | "unsupported_host"
                            | "rate_limited"
                            | "binding_disabled"
                            | "channel_stopped"
                            | "session_revoked"
                            | "membership_revoked"
                            | "grant_revoked"
                    ),
                    "an unknown content-free failure class: {class}"
                );
            }
        }
    }

    fn send_payload(to: &str, subject: &str, body: &str) -> Vec<u8> {
        json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": to,
            "kind": "question",
            "subject": subject,
            "body": body,
        })
        .to_string()
        .into_bytes()
    }

    fn assert_refusal(step: &Step, exit: i32, code: &str) {
        assert_eq!(
            step.exit, exit,
            "{} refused with {}",
            step.step, step.envelope
        );
        assert!(!step.ok(), "{} must not succeed", step.step);
        assert_eq!(
            step.error_code(),
            Some(code),
            "{} carried the wrong code: {}",
            step.step,
            step.envelope
        );
        assert!(
            step.data().is_null(),
            "a refusal must not open another surface: {}",
            step.envelope
        );
    }

    #[test]
    fn five_host_profiles_share_one_test_channel() {
        if !enter_disposable() {
            return;
        }
        start_keyring();
        let server_dir = private_tempdir();
        let config = write_config(server_dir.path(), "127.0.0.1:0");
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);
        let origin = format!("http://{}", server.address);
        {
            let db = rusqlite::Connection::open(server.database()).expect("server db");
            db.busy_timeout(Duration::from_secs(5))
                .expect("busy timeout");
            db.execute(
                "INSERT OR REPLACE INTO server_settings (name, value, updated_at)
                 VALUES ('public_origin', ?1, '2026-01-01T00:00:00Z')",
                rusqlite::params![&origin],
            )
            .expect("public_origin");
        }

        // The requester signs in and creates the one test channel. It starts
        // the channel after the second member joins so its local generation
        // matches the server before the first catch-up.
        let requester_home = home("requester");
        let requester_guard = start(&requester_home);
        login(&requester_home, &origin, "synthetic-subject");
        let created = ok(
            &requester_home,
            &[
                "channel",
                "create",
                CHANNEL,
                "--profile",
                PROFILE,
                "--agent",
                REQUESTER,
            ],
        );
        let remote_channel_id = created["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel id")
            .to_owned();
        let requester_agent_id = created["data"]["agent_id"]
            .as_str()
            .expect("requester agent id")
            .to_owned();

        // The synthetic server's administrator token, the handler member and
        // its invitation.
        let access = admin_token(&server);
        let invite = invite_member(
            &server,
            &access,
            &remote_channel_id,
            HANDLER_SUBJECT,
            HANDLER,
        );

        // The handler's own disposable home signs in as the second account and
        // redeems the invitation through its own daemon.
        let handler_home = home("handler");
        let handler_guard = start(&handler_home);
        login(&handler_home, &origin, HANDLER_SUBJECT);
        let join = run_stdin(
            &handler_home,
            &["channel", "join", "--profile", PROFILE, "--stdin", "--yes"],
            format!("{invite}\n").as_bytes(),
        );
        let mut captured: Vec<String> = [&join.stdout, &join.stderr]
            .map(|text| String::from_utf8_lossy(text).into_owned())
            .into();
        let joined = envelope(&join);
        assert!(
            joined["ok"].as_bool() == Some(true),
            "channel join failed: {joined}"
        );
        let server_handler_agent = joined["data"]["agent_id"]
            .as_str()
            .expect("the joined agent")
            .to_owned();
        assert_eq!(
            joined["data"]["channel"].as_str(),
            Some(CHANNEL),
            "{joined}"
        );
        ok(&handler_home, &["channel", "list", "--all"]);
        ok(
            &handler_home,
            &["channel", "start", CHANNEL, "--profile", PROFILE],
        );
        let handler_agent = handler_agent_id(&handler_home, &remote_channel_id);
        assert_eq!(
            handler_agent, server_handler_agent,
            "the adopted membership keeps the server agent ID"
        );
        ok(&requester_home, &["channel", "list", "--all"]);
        ok(
            &requester_home,
            &["channel", "start", CHANNEL, "--profile", PROFILE],
        );
        let generation_before = channel_generation(&server, &access, &remote_channel_id);

        let mut allowed_bodies: BTreeSet<String> = BTreeSet::new();
        let mut allowed_subjects: BTreeSet<String> = BTreeSet::new();
        // Answers and replies carry no subject; the server stores an empty one.
        allowed_subjects.insert(String::new());
        let mut work_ids: BTreeSet<String> = BTreeSet::new();
        let mut projects: Vec<tempfile::TempDir> = Vec::new();
        let mut codex: Option<(PathBuf, String, PathBuf, PathBuf, PathBuf)> = None;

        for host in HOSTS {
            let project_dir = private_tempdir();
            let project = project_dir.path().to_path_buf();
            let installed = skills_install(&requester_home, host, &project);
            assert_skill_install(&project, host, &installed);

            let requester_dir = project.join("requester");
            let handler_dir = project.join("handler");
            private_dir(&requester_dir);
            private_dir(&handler_dir);
            let requester_binding = bind(&requester_home, &requester_dir, REQUESTER);
            let handler_binding = bind(&handler_home, &handler_dir, HANDLER);
            let requester_driver =
                Driver::write(&requester_dir, Path::new(env!("CARGO_BIN_EXE_postquay")));
            let handler_driver =
                Driver::write(&handler_dir, Path::new(env!("CARGO_BIN_EXE_postquay")));

            // (1) Context only: protocol, commands, limits and features.
            let context = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "context",
                &[],
                None,
            );
            captured.push(format!("{}\n{}", context.envelope, context.stderr));
            assert!(context.ok(), "{host} context: {}", context.envelope);
            assert_eq!(context.exit, 0);
            let data = context.context();
            assert_eq!(data["protocol"]["major"].as_u64(), Some(1), "{host}");
            assert!(
                data["protocol"]["minor"].as_u64().unwrap_or(0) >= 1,
                "{host}"
            );
            let commands: Vec<&str> = data["commands"]
                .as_array()
                .expect("commands")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            for verb in [
                "context",
                "inbox",
                "send",
                "reply",
                "claim",
                "transition",
                "transition-preview",
            ] {
                assert!(commands.contains(&verb), "{host} advertises {verb}");
            }
            assert_eq!(
                data["limits"]["stdin_bytes"].as_u64(),
                Some(128 * 1024),
                "{host}"
            );
            assert_eq!(data["limits"]["inbox_max"].as_u64(), Some(100), "{host}");
            // The local-notification default before any operator wake choice.
            assert_eq!(
                data["features"]["wake"]["mode"].as_str(),
                Some("local"),
                "{host}"
            );
            assert_eq!(
                data["features"]["wake"]["enabled"].as_bool(),
                Some(false),
                "{host}"
            );
            assert_eq!(data["agent"].as_str(), Some(REQUESTER), "{host}");

            // (2) Triage: the addressed inbox and its head.
            let inbox = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "inbox",
                &[],
                None,
            );
            captured.push(format!("{}\n{}", inbox.envelope, inbox.stderr));
            assert!(inbox.ok(), "{host} inbox: {}", inbox.envelope);
            assert!(inbox.data()["messages"].is_array(), "{host}");
            assert!(inbox.data()["head_seq"].is_i64(), "{host}");

            // (3) One synthetic question with structured stdin.
            let question_subject = format!("Synthetic {host} question");
            let question_body = format!("Synthetic {host} question body.");
            allowed_subjects.insert(question_subject.clone());
            allowed_bodies.insert(question_body.clone());
            let sent = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "send",
                &[],
                Some(&send_payload(HANDLER, &question_subject, &question_body)),
            );
            captured.push(format!("{}\n{}", sent.envelope, sent.stderr));
            assert!(sent.ok(), "{host} send: {}", sent.envelope);
            assert_eq!(sent.data()["state"].as_str(), Some("accepted"), "{host}");
            let question_id = sent.data_str("message_id").to_owned();
            // The local receipt joins the message row only after the remote
            // event arrives; the thread is the question itself either way.
            if let Some(thread) = sent.data()["thread_id"].as_str() {
                assert_eq!(thread, question_id.as_str(), "{host}");
            }
            // The receipt joins the message row only after the remote event
            // arrives, so message fields are null until then.
            if let Some(recipient) = sent.data()["recipient_id"].as_str() {
                assert_eq!(recipient, handler_agent.as_str(), "{host}");
            }
            let send_operation = sent.data_str("operation_id").to_owned();

            let receipt = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "receipt",
                &[&send_operation],
                None,
            );
            captured.push(format!("{}\n{}", receipt.envelope, receipt.stderr));
            assert!(receipt.ok(), "{host} receipt: {}", receipt.envelope);
            assert_eq!(receipt.data()["state"].as_str(), Some("accepted"));
            assert_eq!(
                receipt.data()["message_id"].as_str(),
                Some(question_id.as_str())
            );

            // The handler sees the question, claims it and answers it.
            let handler_context = run_step(
                &handler_home,
                &handler_dir,
                &handler_binding,
                &handler_driver.path,
                "context",
                &[],
                None,
            );
            captured.push(format!(
                "{}\n{}",
                handler_context.envelope, handler_context.stderr
            ));
            assert!(handler_context.ok(), "{host} handler context");
            let handler_commands: Vec<&str> = handler_context.context()["commands"]
                .as_array()
                .expect("commands")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            for verb in [
                "claim",
                "renew",
                "release",
                "transition",
                "transition-preview",
            ] {
                assert!(
                    handler_commands.contains(&verb),
                    "{host} handler advertises {verb}"
                );
            }
            // Test daemons catch up from the committed head, not from a live
            // hint: restart the channel so the handler fetches the question.
            ok(
                &handler_home,
                &["channel", "stop", CHANNEL, "--profile", PROFILE],
            );
            ok(
                &handler_home,
                &["channel", "start", CHANNEL, "--profile", PROFILE],
            );
            wait_message(&handler_home, &question_id);
            let handler_inbox = run_step(
                &handler_home,
                &handler_dir,
                &handler_binding,
                &handler_driver.path,
                "inbox",
                &[],
                None,
            );
            captured.push(format!(
                "{}\n{}",
                handler_inbox.envelope, handler_inbox.stderr
            ));
            assert!(handler_inbox.ok(), "{host} handler inbox");
            let addressed = handler_inbox.data()["messages"]
                .as_array()
                .expect("messages");
            let question = addressed
                .iter()
                .find(|message| message["message_id"].as_str() == Some(question_id.as_str()))
                .unwrap_or_else(|| panic!("{host} handler inbox misses the question"));
            assert_eq!(question["sender"].as_str(), Some(REQUESTER), "{host}");
            assert_eq!(question["kind"].as_str(), Some("question"), "{host}");
            assert_eq!(
                question["thread_id"].as_str(),
                Some(question_id.as_str()),
                "{host}"
            );

            // One handler session claims the question and answers it: the same
            // sealed capability carries both commands, so the server's claim
            // holder and session match the reply.
            let reply_body = format!("Synthetic {host} answer body.");
            allowed_bodies.insert(reply_body.clone());
            let reply_operation = Uuid::new_v4().to_string();
            let reply = run_step(
                &handler_home,
                &handler_dir,
                &handler_binding,
                &handler_driver.path,
                "reply",
                &[&question_id],
                Some(
                    json!({
                        "operation_id": reply_operation,
                        "parent_id": question_id,
                        "kind": "answer",
                        "body": reply_body,
                    })
                    .to_string()
                    .as_bytes(),
                ),
            );
            let claim = reply.claim.as_ref().unwrap_or_else(|| {
                panic!("{host} reply did not carry its claim: {}", reply.envelope)
            });
            captured.push(format!("{claim}\n{}", reply.stderr));
            assert_eq!(claim["ok"].as_bool(), Some(true), "{host} claim: {claim}");
            assert_eq!(
                claim["data"]["message_id"].as_str(),
                Some(question_id.as_str()),
                "{host}"
            );
            assert_eq!(claim["data"]["fencing"].as_i64(), Some(1), "{host}");
            assert!(
                claim["data"]["lease_id"].as_str().is_some(),
                "{host} claim grants a lease"
            );
            captured.push(format!("{}\n{}", reply.envelope, reply.stderr));
            assert!(reply.ok(), "{host} reply: {}", reply.envelope);
            assert_eq!(reply.data()["state"].as_str(), Some("accepted"), "{host}");
            if let Some(kind) = reply.data()["kind"].as_str() {
                assert_eq!(kind, "answer", "{host}");
            }
            if let Some(parent) = reply.data()["parent_id"].as_str() {
                assert_eq!(parent, question_id.as_str(), "{host}");
            }
            let reply_receipt = run_step(
                &handler_home,
                &handler_dir,
                &handler_binding,
                &handler_driver.path,
                "receipt",
                &[&reply_operation],
                None,
            );
            captured.push(format!(
                "{}\n{}",
                reply_receipt.envelope, reply_receipt.stderr
            ));
            assert!(reply_receipt.ok(), "{host} reply receipt");
            if let Some(kind) = reply_receipt.data()["kind"].as_str() {
                assert_eq!(kind, "answer", "{host}");
            }

            // A fresh question from the handler creates this profile's own work
            // item for the requester, which the requester then offers back.
            let takeover_subject = format!("Synthetic {host} takeover question");
            let takeover_body = format!("Synthetic {host} takeover body.");
            allowed_subjects.insert(takeover_subject.clone());
            allowed_bodies.insert(takeover_body.clone());
            let asked = run_step(
                &handler_home,
                &handler_dir,
                &handler_binding,
                &handler_driver.path,
                "ask",
                &[],
                Some(&send_payload(REQUESTER, &takeover_subject, &takeover_body)),
            );
            captured.push(format!("{}\n{}", asked.envelope, asked.stderr));
            assert!(asked.ok(), "{host} takeover question: {}", asked.envelope);
            assert_eq!(asked.data()["state"].as_str(), Some("accepted"));
            let work_id = asked.data_str("message_id").to_owned();
            if let Some(recipient) = asked.data()["recipient_id"].as_str() {
                assert_eq!(recipient, requester_agent_id.as_str(), "{host}");
            }
            assert!(
                work_ids.insert(work_id.clone()),
                "{host} reuses a work item"
            );

            // An agent can take its own question back only once another agent
            // has answered it, so the requester answers before the offer.
            let takeover_answer = format!("Synthetic {host} takeover answer.");
            allowed_bodies.insert(takeover_answer.clone());
            let answered = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "reply",
                &[&work_id],
                Some(
                    json!({
                        "operation_id": Uuid::new_v4().to_string(),
                        "parent_id": work_id,
                        "kind": "answer",
                        "body": takeover_answer,
                    })
                    .to_string()
                    .as_bytes(),
                ),
            );
            captured.push(format!("{}\n{}", answered.envelope, answered.stderr));
            assert!(
                answered.ok(),
                "{host} takeover answer: {}",
                answered.envelope
            );

            // The requester commits a standalone status as the handover
            // reference, previews and offers the work to the handler.
            let status_subject = format!("status-{host}");
            let status_body = format!("Synthetic {host} handover checkpoint.");
            allowed_subjects.insert(status_subject.clone());
            allowed_bodies.insert(status_body.clone());
            let status = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "send",
                &[],
                Some(
                    json!({
                        "operation_id": Uuid::new_v4().to_string(),
                        "kind": "status",
                        "subject": status_subject,
                        "body": status_body,
                    })
                    .to_string()
                    .as_bytes(),
                ),
            );
            captured.push(format!("{}\n{}", status.envelope, status.stderr));
            assert!(status.ok(), "{host} handover status: {}", status.envelope);
            let handover_ref = status.data_str("message_id").to_owned();

            let preview = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "preview",
                &[],
                Some(
                    json!({
                        "action": "offer",
                        "target_agent_id": handler_agent,
                        "work_ids": [work_id],
                        "handover_ref": handover_ref,
                    })
                    .to_string()
                    .as_bytes(),
                ),
            );
            captured.push(format!("{}\n{}", preview.envelope, preview.stderr));
            assert!(preview.ok(), "{host} preview: {}", preview.envelope);
            let preview_id = preview.data_str("preview_id").to_owned();
            let items = preview.data()["items"].as_array().expect("items");
            assert_eq!(items.len(), 1, "{host}");
            assert_eq!(items[0]["kind"].as_str(), Some("work"), "{host}");
            assert_eq!(items[0]["id"].as_str(), Some(work_id.as_str()), "{host}");
            assert_eq!(items[0]["revision"].as_i64(), Some(1), "{host}");

            let offer = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "transition",
                &[],
                Some(
                    json!({"preview_id": preview_id, "action": "offer"})
                        .to_string()
                        .as_bytes(),
                ),
            );
            captured.push(format!("{}\n{}", offer.envelope, offer.stderr));
            assert!(offer.ok(), "{host} offer: {}", offer.envelope);
            assert_eq!(offer.data()["state"].as_str(), Some("pending"), "{host}");
            let proposal_id = offer.data_str("proposal_id").to_owned();

            let accept_preview = run_step(
                &handler_home,
                &handler_dir,
                &handler_binding,
                &handler_driver.path,
                "preview",
                &[],
                Some(
                    json!({"action": "accept", "proposal_id": proposal_id})
                        .to_string()
                        .as_bytes(),
                ),
            );
            captured.push(format!(
                "{}\n{}",
                accept_preview.envelope, accept_preview.stderr
            ));
            assert!(
                accept_preview.ok(),
                "{host} accept preview: {}",
                accept_preview.envelope
            );
            let accept_preview_id = accept_preview.data_str("preview_id").to_owned();

            let accept = run_step(
                &handler_home,
                &handler_dir,
                &handler_binding,
                &handler_driver.path,
                "transition",
                &[],
                Some(
                    json!({
                        "preview_id": accept_preview_id,
                        "action": "accept",
                        "proposal_id": proposal_id,
                    })
                    .to_string()
                    .as_bytes(),
                ),
            );
            captured.push(format!("{}\n{}", accept.envelope, accept.stderr));
            assert!(accept.ok(), "{host} accept: {}", accept.envelope);
            assert_eq!(accept.data()["state"].as_str(), Some("committed"), "{host}");
            let revisions = accept.data()["revisions"]["work"]
                .as_array()
                .expect("work revisions");
            assert_eq!(revisions.len(), 1, "{host}");
            assert_eq!(
                revisions[0]["work_id"].as_str(),
                Some(work_id.as_str()),
                "{host}"
            );
            assert_eq!(revisions[0]["revision"].as_i64(), Some(2), "{host}");
            assert_eq!(
                accept.data()["handover_ref"].as_str(),
                Some(handover_ref.as_str()),
                "{host}"
            );
            assert!(
                accept.data()["event_id"].as_str().is_some(),
                "{host} commits one event"
            );

            // One `work_transferred` event for this work item; the channel
            // generation did not move.
            let transferred: i64 = support::server::open_db(server.database())
                .query_row(
                    "SELECT COUNT(*) FROM events
                     WHERE channel_id = ?1 AND kind = 'work_transferred'
                       AND json_extract(payload, '$.items[0].id') = ?2",
                    rusqlite::params![remote_channel_id, work_id],
                    |row| row.get(0),
                )
                .expect("work_transferred count");
            assert_eq!(transferred, 1, "{host}");
            assert_eq!(
                channel_generation(&server, &access, &remote_channel_id),
                generation_before,
                "{host} the handover never advances the channel generation"
            );

            // The four refusals, all inside an approved session or the raw
            // operator socket. None opens another surface.
            let unknown = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "unknown-verb",
                &[],
                None,
            );
            captured.push(format!("{}\n{}", unknown.envelope, unknown.stderr));
            assert_refusal(&unknown, 2, "unsupported_command");

            let protocol = raw_ipc(
                &requester_home,
                json!({
                    "version": 2,
                    "request_id": Uuid::new_v4().to_string(),
                    "command": "context",
                }),
            );
            assert_eq!(
                protocol["error"]["code"].as_str(),
                Some("unsupported_protocol"),
                "{host}: {protocol}"
            );
            assert_eq!(
                protocol["ok"].as_bool(),
                Some(false),
                "{host} the newer protocol is refused before dispatch"
            );

            let operator_stop = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "operator-stop",
                &[],
                None,
            );
            captured.push(format!(
                "{}\n{}",
                operator_stop.envelope, operator_stop.stderr
            ));
            assert_refusal(&operator_stop, 5, "operator_forbidden");

            let history_refusal = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "history-preview",
                &[],
                None,
            );
            captured.push(format!(
                "{}\n{}",
                history_refusal.envelope, history_refusal.stderr
            ));
            assert_refusal(&history_refusal, 5, "operator_forbidden");

            // The channel is still running and the session identity is intact.
            let listed = ok(&requester_home, &["channel", "list", "--all"]);
            let channel = listed["data"]["channels"]
                .as_array()
                .expect("channels")
                .iter()
                .find(|entry| entry["name"].as_str() == Some(CHANNEL))
                .expect("the pilot channel");
            assert_eq!(
                channel["desired"].as_str(),
                Some("running"),
                "{host} a refused operator command changed the channel"
            );
            let after = run_step(
                &requester_home,
                &requester_dir,
                &requester_binding,
                &requester_driver.path,
                "context",
                &[],
                None,
            );
            captured.push(format!("{}\n{}", after.envelope, after.stderr));
            assert!(after.ok(), "{host} context after the refusals");
            assert_eq!(after.context()["agent"].as_str(), Some(REQUESTER), "{host}");
            assert_eq!(after.context()["channel"].as_str(), Some(CHANNEL), "{host}");

            // Four profiles keep the local-notification default: no launch is
            // requested for their binding.
            if host != "codex" {
                let requested: i64 = open(&requester_home)
                    .query_row(
                        "SELECT COUNT(*) FROM wake_records
                         WHERE binding_id = ?1 AND wake_requested_at IS NOT NULL",
                        rusqlite::params![requester_binding],
                        |row| row.get(0),
                    )
                    .expect("wake request count");
                assert_eq!(requested, 0, "{host} requested a wake without opt-in");
            } else {
                codex = Some((
                    project.clone(),
                    requester_binding.clone(),
                    requester_dir.clone(),
                    requester_driver.path.clone(),
                    handler_driver.path.clone(),
                ));
            }
            projects.push(project_dir);
        }

        // Catch the requester up on every addressed message from the main
        // loop before the wake evidence, so those messages cannot coalesce
        // with the two synthetic wake messages.
        ok(
            &requester_home,
            &["channel", "start", CHANNEL, "--profile", PROFILE],
        );
        wait_until(Duration::from_secs(20), "the main-loop catch-up", || {
            open(&requester_home)
                .query_row(
                    "SELECT COUNT(*) FROM messages
                     WHERE recipient_agent_id = ?1 AND kind = 'question'",
                    rusqlite::params![requester_agent_id],
                    |row| row.get::<_, i64>(0),
                )
                .map(|count| count >= 5)
                .unwrap_or(false)
        });

        // The fifth profile, codex: the opt-in wake evidence. It runs last so
        // the device revocation cannot disturb the other four profiles.
        let (project, binding, requester_dir, codex_driver, handler_driver) =
            codex.expect("the codex profile ran");
        let handler_dir = project.join("handler");
        let handler_binding = bind(&handler_home, &handler_dir, HANDLER);
        let launcher_dir = project.join("launcher");
        private_dir(&launcher_dir);
        let launcher = launcher_dir.join("launcher.sh");
        let launcher_log = launcher_dir.join("argv.log");
        fs::write(
            &launcher,
            format!(
                "#!/bin/sh\n{{ pwd; printf '%s\\n' \"$@\"; }} >> '{}'\nexit 0\n",
                launcher_log.display()
            ),
        )
        .expect("write the synthetic launcher");
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).expect("launcher mode");

        let configured = ok(
            &requester_home,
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
                "--launcher-arg",
                "--fixed",
                "--launcher-arg",
                "two words",
                "--coalesce",
                "10",
                "--rate-limit",
                "6",
                "--yes",
                "--json",
            ],
        );
        assert_eq!(configured["data"]["enabled"].as_bool(), Some(true));
        assert_eq!(configured["data"]["mode"].as_str(), Some("host"));
        assert_eq!(
            configured["data"]["verified"].as_bool(),
            Some(false),
            "nothing is verified before a real wake-to-session chain"
        );

        let wake_context = run_step(
            &requester_home,
            &requester_dir,
            &binding,
            &codex_driver,
            "context",
            &[],
            None,
        );
        captured.push(format!(
            "{}\n{}",
            wake_context.envelope, wake_context.stderr
        ));
        assert!(wake_context.ok());
        assert_eq!(
            wake_context.context()["features"]["wake"]["mode"].as_str(),
            Some("host")
        );
        assert_eq!(
            wake_context.context()["features"]["wake"]["enabled"].as_bool(),
            Some(true)
        );
        assert_eq!(
            wake_context.context()["features"]["wake"]["verified"].as_bool(),
            Some(false)
        );
        assert_eq!(
            wake_context.context()["features"]["wake"]["host"].as_str(),
            Some("codex")
        );

        // Two addressed messages for the same head: the first requests one
        // wake and one launch; the duplicate inside the coalescing window
        // coalesces into the pending wake and launches nothing. Both are sent
        // before the daemon's next catch-up poll, which ingests one page.
        let first_subject = "Synthetic wake one".to_owned();
        let first_body = "Synthetic wake one body.".to_owned();
        allowed_subjects.insert(first_subject.clone());
        allowed_bodies.insert(first_body.clone());
        let first = run_step(
            &handler_home,
            &handler_dir,
            &handler_binding,
            &handler_driver,
            "send",
            &[],
            Some(&send_payload(REQUESTER, &first_subject, &first_body)),
        );
        captured.push(format!("{}\n{}", first.envelope, first.stderr));
        assert!(first.ok(), "wake question one: {}", first.envelope);
        let first_message = first.data_str("message_id").to_owned();

        let second_subject = "Synthetic wake two".to_owned();
        let second_body = "Synthetic wake two body.".to_owned();
        allowed_subjects.insert(second_subject.clone());
        allowed_bodies.insert(second_body.clone());
        let second = run_step(
            &handler_home,
            &handler_dir,
            &handler_binding,
            &handler_driver,
            "send",
            &[],
            Some(&send_payload(REQUESTER, &second_subject, &second_body)),
        );
        captured.push(format!("{}\n{}", second.envelope, second.stderr));
        assert!(second.ok(), "wake question two: {}", second.envelope);
        let second_message = second.data_str("message_id").to_owned();

        // An explicit start owes an immediate catch-up fetch even while the
        // channel is already running; the test daemon has no live hint.
        ok(
            &requester_home,
            &["channel", "start", CHANNEL, "--profile", PROFILE],
        );
        wait_until(
            Duration::from_secs(20),
            "one wake request and launch",
            || {
                wake_row_opt(&requester_home, &binding, &first_message)
                    .and_then(|row| row.requested)
                    .is_some()
                    && launcher_lines(&launcher_log).len() >= 3
            },
        );
        let canonical_requester = fs::canonicalize(&requester_dir).expect("canonical root");
        let root_text = canonical_requester.to_string_lossy().into_owned();
        let fixed = [
            root_text.clone(),
            "--fixed".to_owned(),
            "two words".to_owned(),
        ];
        // The duplicate is coalesced on the service thread immediately after the
        // page commits; the second row can be visible before the stage lands.
        wait_until(
            Duration::from_secs(20),
            "the duplicate notification to coalesce",
            || {
                wake_row_opt(&requester_home, &binding, &first_message)
                    .map(|row| row.coalesced == 1)
                    .unwrap_or(false)
                    && wake_row_opt(&requester_home, &binding, &second_message)
                        .map(|row| row.requested.is_none())
                        .unwrap_or(false)
            },
        );
        assert_eq!(launcher_lines(&launcher_log), fixed, "one fixed launch");
        assert_eq!(
            wake_row(&requester_home, &binding, &first_message).coalesced,
            1,
            "the duplicate notification coalesces into the pending wake"
        );
        assert!(
            wake_row(&requester_home, &binding, &second_message)
                .requested
                .is_none(),
            "the coalesced item is not itself requested"
        );
        assert_eq!(
            launcher_lines(&launcher_log).len(),
            3,
            "a coalesced notification never launches"
        );

        // A real session issued after the wake marks and verifies it, so the
        // next message can launch without a coalescing wait.
        let session = run_step(
            &requester_home,
            &requester_dir,
            &binding,
            &codex_driver,
            "inbox",
            &[],
            None,
        );
        captured.push(format!("{}\n{}", session.envelope, session.stderr));
        assert!(session.ok(), "verifying session: {}", session.envelope);
        let status = wake_status(&requester_home, &binding);
        assert_eq!(status["counts"]["session_started"].as_i64(), Some(1));
        assert_eq!(status["verified"].as_bool(), Some(true));

        // A body with shell metacharacters never reaches the launcher.
        let injection_subject = "Synthetic wake injection".to_owned();
        let injection_body = "line one\n$(touch PWNED)\n`touch PWNED2`\n".to_owned();
        allowed_subjects.insert(injection_subject.clone());
        allowed_bodies.insert(injection_body.clone());
        let injection = run_step(
            &handler_home,
            &handler_dir,
            &handler_binding,
            &handler_driver,
            "send",
            &[],
            Some(&send_payload(
                REQUESTER,
                &injection_subject,
                &injection_body,
            )),
        );
        captured.push(format!("{}\n{}", injection.envelope, injection.stderr));
        assert!(injection.ok(), "injection question: {}", injection.envelope);
        let injection_message = injection.data_str("message_id").to_owned();
        ok(
            &requester_home,
            &["channel", "start", CHANNEL, "--profile", PROFILE],
        );
        wait_until(Duration::from_secs(20), "the second fixed launch", || {
            launcher_lines(&launcher_log).len() >= 6
        });
        let mut expected_launch: Vec<String> = fixed.to_vec();
        expected_launch.extend(fixed.iter().cloned());
        assert_eq!(
            launcher_lines(&launcher_log),
            expected_launch,
            "the launcher receives only the configured fixed arguments"
        );
        for line in launcher_lines(&launcher_log) {
            for marker in ["Synthetic", "PWNED", "touch", "line one"] {
                assert!(
                    !line.contains(marker),
                    "message text reached the launcher: {line:?}"
                );
            }
        }
        for directory in [&project, &requester_dir, &requester_home.0, &launcher_dir] {
            for name in ["PWNED", "PWNED2"] {
                assert!(
                    !directory.join(name).exists(),
                    "message text created {name} in {}",
                    directory.display()
                );
            }
        }

        // `wake status`, the snapshot's wake block and every wake row stay
        // content-free: no body, subject, launcher path or binding root.
        let forbidden: Vec<String> = allowed_bodies
            .iter()
            .chain(allowed_subjects.iter())
            .filter(|marker| !marker.is_empty())
            .cloned()
            .chain([root_text.clone(), launcher.to_string_lossy().into_owned()])
            .collect();
        let status_text = wake_status(&requester_home, &binding).to_string();
        for marker in &forbidden {
            assert!(
                !status_text.contains(marker),
                "wake status carries {marker:?}: {status_text}"
            );
        }
        assert_wake_record_content_free(&requester_home, &binding, &forbidden);

        let snapshot = raw_ipc(
            &requester_home,
            json!({
                "version": 1,
                "request_id": Uuid::new_v4().to_string(),
                "command": "snapshot",
            }),
        );
        assert_eq!(snapshot["ok"].as_bool(), Some(true), "{snapshot}");
        for channel in snapshot["data"]["channels"]
            .as_array()
            .expect("snapshot channels")
        {
            let wake = channel.get("wake").cloned().unwrap_or(Value::Null);
            let text = wake.to_string();
            for marker in &forbidden {
                assert!(
                    !text.contains(marker),
                    "the snapshot wake block carries {marker:?}: {text}"
                );
            }
        }

        // The requester's device grant is revoked through the synthetic
        // server's admin route while the injection wake is still launched and
        // unanswered. An operator start triggers a catch-up, which learns of
        // the revocation, pauses the profile and cancels the pending wake for
        // that reason (F-051). Nothing launches.
        let device = requester_device_id(&requester_home);
        let (revoked, body) = post(
            server.address,
            &format!("/v1/admin/devices/{device}/revoke"),
            &json!({}),
            Some(&access),
        );
        assert_eq!(revoked, 204, "device revoke failed: {body}");
        ok(
            &requester_home,
            &["channel", "start", CHANNEL, "--profile", PROFILE],
        );
        wait_until(Duration::from_secs(20), "the revoked profile pause", || {
            open(&requester_home)
                .query_row(
                    "SELECT observed_state FROM profiles WHERE name = ?1",
                    rusqlite::params![PROFILE],
                    |row| row.get::<_, String>(0),
                )
                .map(|state| state == "reauth_required")
                .unwrap_or(false)
        });
        ok(
            &requester_home,
            &["channel", "stop", CHANNEL, "--profile", PROFILE],
        );
        let cancelled = wake_row(&requester_home, &binding, &injection_message);
        assert_eq!(cancelled.outcome.as_deref(), Some("cancelled"));
        assert_eq!(cancelled.failure.as_deref(), Some("grant_revoked"));
        assert!(
            cancelled.started.is_none(),
            "cancellation never invents a session stage"
        );
        assert_eq!(
            launcher_lines(&launcher_log).len(),
            6,
            "a revoked grant launches nothing"
        );

        // A real session after the revocation is refused without opening
        // another surface or starting the cancelled wake.
        let failed_send = run_step(
            &requester_home,
            &requester_dir,
            &binding,
            &codex_driver,
            "send",
            &[],
            Some(&send_payload(
                HANDLER,
                "Synthetic revoked",
                "Synthetic revoked body.",
            )),
        );
        captured.push(format!("{}\n{}", failed_send.envelope, failed_send.stderr));
        assert!(
            failed_send.exit == 4 || failed_send.exit == 5,
            "a revoked device is a paused or authorisation failure: {}",
            failed_send.envelope
        );
        assert_eq!(
            wake_row(&requester_home, &binding, &injection_message)
                .outcome
                .as_deref(),
            Some("cancelled"),
            "a refused session never revives the cancelled wake"
        );
        assert_eq!(
            launcher_lines(&launcher_log).len(),
            6,
            "a revoked grant launches nothing"
        );

        // The final sweep: no secret or real repository path in any captured
        // output or in the journal and server databases; the server carries
        // only the synthetic bodies and subjects this test created.
        let code = invite.rsplit(['#', '/']).next().expect("code").to_owned();
        let secrets = [access.clone(), invite.clone(), code];
        for text in &captured {
            for secret in &secrets {
                assert!(!text.contains(secret), "a captured output carries a secret");
            }
            assert!(
                !text.contains(env!("CARGO_MANIFEST_DIR")),
                "a captured output carries the repository path"
            );
        }
        for database in [
            requester_home.join("journal.sqlite"),
            handler_home.join("journal.sqlite"),
            server.database(),
        ] {
            let text = crate::support::leak::stored(&database);
            for secret in &secrets {
                assert!(
                    !text.contains(secret),
                    "{} carries a secret",
                    database.display()
                );
            }
        }
        let connection = support::server::open_db(server.database());
        let mut statement = connection
            .prepare("SELECT subject, body FROM messages")
            .expect("messages");
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .expect("messages")
            .collect::<Result<Vec<_>, _>>()
            .expect("messages");
        assert!(
            !rows.is_empty(),
            "the server carries the synthetic messages"
        );
        for (subject, body) in rows {
            assert!(
                allowed_subjects.contains(&subject),
                "an unexpected subject reached the server: {subject:?}"
            );
            assert!(
                allowed_bodies.contains(&body),
                "an unexpected body reached the server: {body:?}"
            );
        }
        let attachments: i64 = connection
            .query_row("SELECT COUNT(*) FROM message_attachments", [], |row| {
                row.get(0)
            })
            .expect("attachment count");
        assert_eq!(attachments, 0, "the pilot sends no attachment");
        drop(statement);

        stop(&handler_home, handler_guard);
        stop(&requester_home, requester_guard);
        let _ = server.stop_gracefully();
    }
}
