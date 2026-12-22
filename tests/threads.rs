//! F-027 end-to-end threaded conversations across two daemons.
//!
//! This target is Linux-only because it uses the real daemon, the real
//! `postquay serve` binary and a disposable Secret Service. It never touches a
//! real identity provider, keyring, agent message or remote channel. macOS and
//! Windows native evidence is deferred to F-065.

mod support;

#[cfg(target_os = "linux")]
mod acceptance {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Write;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::thread::sleep;
    use std::time::{Duration, Instant};
    use support::oidc::TestIssuer;
    use support::server::{TestServer, get, post, private_tempdir, wait_until_ready};
    use uuid::Uuid;

    const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_THREADS";
    const ORG: &str = "44444444-4444-4444-8444-444444444444";
    const TEST_NAME: &str =
        "acceptance::two_daemons_complete_one_thread_and_reject_invalid_replies";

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
            "the disposable Secret Service thread flow failed"
        );
        false
    }

    fn private_dir(path: &Path) {
        std::fs::create_dir_all(path).expect("create directory");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
        listener.local_addr().expect("local address").port()
    }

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

    fn run_stdin(home: &Path, args: &[&str], input: &[u8]) -> Output {
        use std::io::Write;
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
            .expect("write stdin");
        child.wait_with_output().expect("wait postquay")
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

    fn kill_daemon(mut guard: DaemonGuard) {
        let _ = guard.child.kill();
        let _ = guard.child.wait();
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

    fn exchange(
        server: &TestServer,
        issuer: &TestIssuer,
        subject: &str,
        nonce: &str,
        hostname: &str,
    ) -> Value {
        let token = issuer.browser_token(subject, nonce);
        let (status, body) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "id_token": token,
                "flow": "browser",
                "nonce": nonce,
                "organisation_id": ORG,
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

    fn add_member(server: &TestServer, issuer: &TestIssuer, admin_token: &str, subject: &str) {
        let (status, body) = post(
            server.address,
            "/v1/admin/members",
            &json!({
                "role": "member",
                "kind": "human",
                "issuer": issuer.issuer(),
                "subject": subject,
            }),
            Some(admin_token),
        );
        assert_eq!(status, 201, "add member failed: {body}");
    }

    fn invite(
        server: &TestServer,
        admin_token: &str,
        account_id: &str,
        channel_id: &str,
        agent_name: &str,
    ) -> String {
        let (status, invitation) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/invitations"),
            &json!({"intended_account_id": account_id, "agent_name": agent_name}),
            Some(admin_token),
        );
        assert_eq!(status, 201, "invitation creation failed: {invitation}");
        invitation["invite"].as_str().expect("invite").to_owned()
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

    fn login(home: &Path, issuer: &TestIssuer, subject: &str, profile: &str, origin: &str) {
        issuer.set_next_subject(subject);
        let output = run(
            home,
            &[
                "login",
                "--profile",
                profile,
                "--origin",
                origin,
                "--device-code",
                "--yes",
            ],
        );
        let value = envelope(&output);
        assert!(
            output.status.success(),
            "login {subject} failed: {value} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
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

    fn session_run_stdin(
        home: &Path,
        cwd: &Path,
        binding: &str,
        args: &[&str],
        input: &[u8],
    ) -> Output {
        use std::io::Write;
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
            .write_all(input)
            .expect("write stdin");
        child.wait_with_output().expect("wait session")
    }

    fn agent_send(home: &Path, cwd: &Path, binding: &str, payload: &Value) -> Output {
        session_run_stdin(
            home,
            cwd,
            binding,
            &["agent", "send", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    }

    fn agent_reply(home: &Path, cwd: &Path, binding: &str, payload: &Value) -> Output {
        session_run_stdin(
            home,
            cwd,
            binding,
            &["agent", "reply", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    }

    fn agent_resolve(home: &Path, cwd: &Path, binding: &str, payload: &Value) -> Output {
        session_run_stdin(
            home,
            cwd,
            binding,
            &["agent", "resolve", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    }

    fn wait_sync(home: &Path, limit: Duration) {
        let deadline = Instant::now() + limit;
        loop {
            let output = run(home, &["sync", "status", "--json"]);
            let value = envelope(&output);
            let channels = value["data"]["channels"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !channels.is_empty()
                && channels.iter().all(|channel| {
                    channel["lag"].as_i64() == Some(0) && channel["state"].as_str() == Some("idle")
                })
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

    fn restart(home: &Path, guard: DaemonGuard) -> DaemonGuard {
        kill_daemon(guard);
        let guard = start_daemon(home);
        wait_sync(home, Duration::from_secs(20));
        guard
    }

    fn wait_inbox(
        home: &Path,
        cwd: &Path,
        binding: &str,
        expected: usize,
        limit: Duration,
    ) -> Value {
        let deadline = Instant::now() + limit;
        loop {
            let output = session_run(home, cwd, binding, &["agent", "inbox", "--json"]);
            if output.status.success() {
                let value = envelope(&output);
                if value["data"]["count"].as_u64() == Some(expected as u64) {
                    return value;
                }
            }
            assert!(
                Instant::now() < deadline,
                "inbox did not reach {expected} messages"
            );
            sleep(Duration::from_millis(25));
        }
    }

    fn thread(home: &Path, cwd: &Path, binding: &str, thread_id: &str) -> Value {
        let output = session_run(
            home,
            cwd,
            binding,
            &["agent", "thread", thread_id, "--json"],
        );
        let value = envelope(&output);
        assert!(output.status.success(), "thread failed: {value}");
        value
    }

    #[test]
    fn two_daemons_complete_one_thread_and_reject_invalid_replies() {
        if !enter_disposable(TEST_NAME) {
            return;
        }
        start_gnome_keyring();
        let issuer = TestIssuer::start();
        let server_dir = private_tempdir();
        let server_port = free_port();
        let origin = format!("http://127.0.0.1:{server_port}");
        let config = write_config(
            server_dir.path(),
            &format!("127.0.0.1:{server_port}"),
            &origin,
            &issuer,
        );
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);

        let admin = admin_token(&issuer, &server);
        add_member(&server, &issuer, &admin, "subject-a");
        add_member(&server, &issuer, &admin, "subject-b");
        let a = exchange(&server, &issuer, "subject-a", "nonce-a", "host-a");
        let b = exchange(&server, &issuer, "subject-b", "nonce-b", "host-b");
        let a_token = access(&a);
        let b_account = b["account"]["account_id"]
            .as_str()
            .expect("b account")
            .to_owned();

        // Two machines, two daemons, separate state directories and credentials.
        let home_a = private_tempdir();
        let home_b = private_tempdir();
        let mut daemon_a = start_daemon(home_a.path());
        let mut daemon_b = start_daemon(home_b.path());
        login(home_a.path(), &issuer, "subject-a", "a", &origin);
        login(home_b.path(), &issuer, "subject-b", "b", &origin);

        let created = ok(
            home_a.path(),
            &[
                "channel",
                "create",
                "threads",
                "--profile",
                "a",
                "--agent",
                "requester",
            ],
        );
        let remote_channel_id = created["data"]["remote_channel_id"]
            .as_str()
            .expect("remote channel")
            .to_owned();
        ok(
            home_a.path(),
            &["channel", "start", "threads", "--profile", "a"],
        );

        let invite = invite(&server, &admin, &b_account, &remote_channel_id, "answerer");
        let join = run_stdin(
            home_b.path(),
            &["channel", "join", "--profile", "b", "--stdin", "--yes"],
            format!("{invite}\n").as_bytes(),
        );
        let joined = envelope(&join);
        assert!(
            join.status.success(),
            "join failed: {joined} stderr={}",
            String::from_utf8_lossy(&join.stderr)
        );
        assert_eq!(
            joined["data"]["channel"].as_str(),
            Some("threads"),
            "{joined}"
        );

        let workspace_a = private_tempdir();
        let workspace_b = private_tempdir();
        let binding_a = ok(
            home_a.path(),
            &[
                "bind",
                workspace_a.path().to_str().expect("workspace a"),
                "--channel",
                "threads",
                "--profile",
                "a",
                "--agent",
                "requester",
            ],
        )["data"]["binding"]
            .as_str()
            .expect("binding a")
            .to_owned();
        let binding_b = ok(
            home_b.path(),
            &[
                "bind",
                workspace_b.path().to_str().expect("workspace b"),
                "--channel",
                "threads",
                "--profile",
                "b",
                "--agent",
                "answerer",
            ],
        )["data"]["binding"]
            .as_str()
            .expect("binding b")
            .to_owned();

        // A asks; B acknowledges, then answers. A clarifies; B answers; A resolves.
        let question = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": "answerer",
            "kind": "question",
            "subject": "Confirm the staging window",
            "body": "Is Friday approved?",
        });
        let output = agent_send(home_a.path(), workspace_a.path(), &binding_a, &question);
        let sent = envelope(&output);
        assert!(
            output.status.success(),
            "question failed: {sent} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let root_id = sent["data"]["message_id"]
            .as_str()
            .expect("root message")
            .to_owned();
        let thread_id = root_id.clone();
        // The test daemons rely on the channel's catch-up, not on a live hint,
        // so restarting a daemon makes it fetch the committed head.
        daemon_a = restart(home_a.path(), daemon_a);
        // Starting B after the question forces the initial catch-up to read the
        // committed head, exactly like a second machine coming online.
        ok(
            home_b.path(),
            &["channel", "start", "threads", "--profile", "b"],
        );
        wait_sync(home_b.path(), Duration::from_secs(20));
        let inbox_b = wait_inbox(
            home_b.path(),
            workspace_b.path(),
            &binding_b,
            1,
            Duration::from_secs(20),
        );
        assert_eq!(
            inbox_b["data"]["messages"][0]["thread_state"].as_str(),
            Some("open")
        );
        assert_eq!(
            inbox_b["data"]["messages"][0]["requester"]["agent"].as_str(),
            Some("requester")
        );

        // A cannot acknowledge or answer its own question.
        let own_ack = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": root_id,
            "kind": "ack",
            "body": "",
        });
        let output = agent_reply(home_a.path(), workspace_a.path(), &binding_a, &own_ack);
        assert_eq!(output.status.code(), Some(5));
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("not_requester")
        );

        let ack = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": root_id,
            "kind": "ack",
            "body": "On it.",
        });
        let output = agent_reply(home_b.path(), workspace_b.path(), &binding_b, &ack);
        let ack_value = envelope(&output);
        assert!(output.status.success(), "ack failed: {ack_value}");
        let ack_id = ack_value["data"]["message_id"]
            .as_str()
            .expect("ack id")
            .to_owned();

        // Never acknowledge an acknowledgement.
        let ack_loop = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": ack_id,
            "kind": "ack",
            "body": "",
        });
        let output = agent_reply(home_b.path(), workspace_b.path(), &binding_b, &ack_loop);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("invalid_parent")
        );

        let answer = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": root_id,
            "kind": "answer",
            "body": "Friday is approved.",
        });
        let output = agent_reply(home_b.path(), workspace_b.path(), &binding_b, &answer);
        let answer_value = envelope(&output);
        assert!(output.status.success(), "answer failed: {answer_value}");
        let answer_id = answer_value["data"]["message_id"]
            .as_str()
            .expect("answer id")
            .to_owned();

        daemon_a = restart(home_a.path(), daemon_a);
        let thread_a = thread(home_a.path(), workspace_a.path(), &binding_a, &thread_id);
        assert_eq!(thread_a["data"]["state"].as_str(), Some("answered"));

        // B cannot resolve A's thread.
        let owner_resolve = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": answer_id,
            "body": "not mine",
        });
        let output = agent_resolve(
            home_b.path(),
            workspace_b.path(),
            &binding_b,
            &owner_resolve,
        );
        assert_eq!(output.status.code(), Some(5));
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("not_requester")
        );

        let clarification = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": answer_id,
            "kind": "clarification",
            "body": "Which environment?",
        });
        let output = agent_reply(
            home_a.path(),
            workspace_a.path(),
            &binding_a,
            &clarification,
        );
        let clarification_value = envelope(&output);
        assert!(
            output.status.success(),
            "clarification failed: {clarification_value}"
        );
        let clarification_id = clarification_value["data"]["message_id"]
            .as_str()
            .expect("clarification id")
            .to_owned();
        daemon_b = restart(home_b.path(), daemon_b);
        let second_answer = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": clarification_id,
            "kind": "answer",
            "body": "Staging.",
        });
        let output = agent_reply(
            home_b.path(),
            workspace_b.path(),
            &binding_b,
            &second_answer,
        );
        let second_answer_value = envelope(&output);
        assert!(
            output.status.success(),
            "second answer failed: {second_answer_value}"
        );
        let second_answer_id = second_answer_value["data"]["message_id"]
            .as_str()
            .expect("second answer id")
            .to_owned();
        daemon_a = restart(home_a.path(), daemon_a);

        let resolution = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": second_answer_id,
            "body": "Approved.",
        });
        let output = agent_resolve(home_a.path(), workspace_a.path(), &binding_a, &resolution);
        let resolved = envelope(&output);
        assert!(output.status.success(), "resolve failed: {resolved}");
        let resolution_id = resolved["data"]["message_id"]
            .as_str()
            .expect("resolution id")
            .to_owned();
        daemon_a = restart(home_a.path(), daemon_a);
        daemon_b = restart(home_b.path(), daemon_b);

        // Resolved is terminal.
        let after = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": second_answer_id,
            "kind": "status",
            "subject": "open",
            "body": "",
        });
        let output = agent_reply(home_b.path(), workspace_b.path(), &binding_b, &after);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("thread_resolved")
        );

        // Both machines read the same derived state, requester and rows once.
        let mut expected_thread_ids = vec![
            root_id.clone(),
            ack_id.clone(),
            answer_id.clone(),
            clarification_id.clone(),
            second_answer_id.clone(),
            resolution_id.clone(),
        ];
        expected_thread_ids.sort_unstable();
        let mut observed_thread_ids: Vec<String> = Vec::new();
        for (home, workspace, binding) in [
            (home_a.path(), workspace_a.path(), binding_a.as_str()),
            (home_b.path(), workspace_b.path(), binding_b.as_str()),
        ] {
            let value = thread(home, workspace, binding, &thread_id);
            assert_eq!(value["data"]["state"].as_str(), Some("resolved"));
            assert_eq!(value["data"]["resolved_by"].as_str(), Some("requester"));
            assert_eq!(value["data"]["count"].as_u64(), Some(6));
            assert_eq!(
                value["data"]["messages"][0]["kind"].as_str(),
                Some("question")
            );
            assert_eq!(value["data"]["messages"][1]["kind"].as_str(), Some("ack"));
            assert_eq!(
                value["data"]["messages"][2]["kind"].as_str(),
                Some("answer")
            );
            assert_eq!(
                value["data"]["messages"][3]["kind"].as_str(),
                Some("clarification")
            );
            assert_eq!(
                value["data"]["messages"][4]["kind"].as_str(),
                Some("answer")
            );
            assert_eq!(
                value["data"]["messages"][5]["kind"].as_str(),
                Some("resolution")
            );
            let inbox = envelope(&session_run(
                home,
                workspace,
                binding,
                &["agent", "inbox", "--json"],
            ));
            let messages = inbox["data"]["messages"].as_array().expect("inbox");
            let rows: Vec<&Value> = messages
                .iter()
                .filter(|message| message["thread_id"].as_str() == Some(thread_id.as_str()))
                .collect();
            // The inbox is recipient-scoped, so each side holds the three
            // thread messages addressed to it: exactly one row per message ID,
            // never a duplicate from a re-fetch or restart.
            assert_eq!(
                rows.len(),
                3,
                "each inbox holds one row for each of its three addressed messages: {inbox}"
            );
            let mut ids: Vec<&str> = Vec::new();
            for message in &rows {
                let id = message["message_id"].as_str().expect("inbox message id");
                assert!(
                    !ids.contains(&id),
                    "duplicate inbox row for message {id}: {inbox}"
                );
                ids.push(id);
                observed_thread_ids.push(id.to_owned());
            }
            assert!(
                rows.iter()
                    .all(|message| message["thread_state"].as_str() == Some("resolved")),
                "{inbox}"
            );
        }
        observed_thread_ids.sort_unstable();
        observed_thread_ids.dedup();
        assert_eq!(
            observed_thread_ids, expected_thread_ids,
            "the two inboxes together hold each distinct thread message exactly once"
        );

        // Restart both machines: no duplicate rows and the state survives.
        kill_daemon(daemon_a);
        kill_daemon(daemon_b);
        let daemon_a = start_daemon(home_a.path());
        let mut daemon_b = start_daemon(home_b.path());
        wait_sync(home_a.path(), Duration::from_secs(20));
        wait_sync(home_b.path(), Duration::from_secs(20));
        let after_a = thread(home_a.path(), workspace_a.path(), &binding_a, &thread_id);
        let after_b = thread(home_b.path(), workspace_b.path(), &binding_b, &thread_id);
        assert_eq!(after_a["data"]["count"].as_u64(), Some(6));
        assert_eq!(after_b["data"]["count"].as_u64(), Some(6));
        assert_eq!(after_a["data"]["state"].as_str(), Some("resolved"));
        assert_eq!(after_b["data"]["state"].as_str(), Some("resolved"));

        // A cross-channel parent is refused.
        let other = ok(
            home_a.path(),
            &[
                "channel",
                "create",
                "other",
                "--profile",
                "a",
                "--agent",
                "requester-other",
            ],
        );
        let other_remote_id = other["data"]["remote_channel_id"]
            .as_str()
            .expect("other channel")
            .to_owned();
        let other_agent = other["data"]["agent_id"]
            .as_str()
            .expect("other agent")
            .to_owned();
        // Publish a top-level question in the other channel through the real
        // route. A broadcast question has no recipient.
        let other_generation = channel_generation(&server, &a_token, &other_remote_id);
        let other_session = create_session(&server, &a_token, &other_remote_id, &other_agent);
        let other_root = Uuid::new_v4().to_string();
        let (status, body) = post(
            server.address,
            &format!("/v1/channels/{other_remote_id}/messages"),
            &json!({
                "message_id": other_root,
                "operation_id": Uuid::new_v4().to_string(),
                "generation": other_generation,
                "session_id": other_session,
                "kind": "question",
                "subject": "Other channel",
                "body": "Elsewhere.",
            }),
            Some(&a_token),
        );
        assert_eq!(status, 201, "other question failed: {body}");
        let cross = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": other_root,
            "kind": "answer",
            "body": "",
        });
        let output = agent_reply(home_b.path(), workspace_b.path(), &binding_b, &cross);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("invalid_parent")
        );

        // An unanswered question stays open for the whole run.
        let open_question = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": "answerer",
            "kind": "question",
            "subject": "Still waiting",
            "body": "No answer yet.",
        });
        let output = agent_send(
            home_a.path(),
            workspace_a.path(),
            &binding_a,
            &open_question,
        );
        let open_value = envelope(&output);
        assert!(
            output.status.success(),
            "open question failed: {open_value}"
        );
        let open_thread = open_value["data"]["message_id"]
            .as_str()
            .expect("open thread")
            .to_owned();
        daemon_b = restart(home_b.path(), daemon_b);
        let open_b = thread(home_b.path(), workspace_b.path(), &binding_b, &open_thread);
        assert_eq!(open_b["data"]["state"].as_str(), Some("open"));

        stop_daemon(home_a.path(), daemon_a);
        stop_daemon(home_b.path(), daemon_b);
        let _ = server.stop_gracefully();
        let _ = other_remote_id;
    }

    #[test]
    fn reassignment_keeps_the_thread_open_and_refuses_the_new_holder() {
        if !enter_disposable(
            "acceptance::reassignment_keeps_the_thread_open_and_refuses_the_new_holder",
        ) {
            return;
        }
        start_gnome_keyring();
        let issuer = TestIssuer::start();
        let server_dir = private_tempdir();
        let server_port = free_port();
        let origin = format!("http://127.0.0.1:{server_port}");
        let config = write_config(
            server_dir.path(),
            &format!("127.0.0.1:{server_port}"),
            &origin,
            &issuer,
        );
        let server = TestServer::start(&config, server_dir);
        wait_until_ready(server.address);

        let admin = admin_token(&issuer, &server);
        add_member(&server, &issuer, &admin, "subject-a");
        add_member(&server, &issuer, &admin, "subject-b");
        let a = exchange(&server, &issuer, "subject-a", "nonce-a2", "host-a2");
        let b = exchange(&server, &issuer, "subject-b", "nonce-b2", "host-b2");
        let a_token = access(&a);
        let b_token = access(&b);
        let b_account = b["account"]["account_id"]
            .as_str()
            .expect("b account")
            .to_owned();

        // A full-history channel: the reassigned membership keeps visible_from_seq
        // 1, so the new holder can read the old thread and is refused on the
        // immutable attribution account rather than on an invisible parent.
        let created = post(
            server.address,
            "/v1/channels",
            &json!({
                "name": "reassigned",
                "history_policy": "full",
                "agent": "requester2",
            }),
            Some(&a_token),
        );
        assert_eq!(created.0, 201, "channel create failed: {}", created.1);
        let channel_id = created.1["channel_id"]
            .as_str()
            .expect("channel id")
            .to_owned();
        let requester_agent = created.1["agent_id"]
            .as_str()
            .expect("requester agent")
            .to_owned();

        let home_b = private_tempdir();
        let mut daemon_b = start_daemon(home_b.path());
        login(home_b.path(), &issuer, "subject-b", "b", &origin);
        let invite = invite(&server, &admin, &b_account, &channel_id, "answerer2");
        let join = run_stdin(
            home_b.path(),
            &["channel", "join", "--profile", "b", "--stdin", "--yes"],
            format!("{invite}\n").as_bytes(),
        );
        let joined = envelope(&join);
        assert!(
            join.status.success(),
            "join failed: {joined} stderr={}",
            String::from_utf8_lossy(&join.stderr)
        );
        assert_eq!(joined["data"]["channel"].as_str(), Some("reassigned"));

        // A publishes an unanswered question addressed to B's joined agent.
        let generation = channel_generation(&server, &a_token, &channel_id);
        let a_session = create_session(&server, &a_token, &channel_id, &requester_agent);
        let root_id = Uuid::new_v4().to_string();
        let (status, body) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/messages"),
            &json!({
                "message_id": root_id,
                "operation_id": Uuid::new_v4().to_string(),
                "generation": generation,
                "session_id": a_session,
                "kind": "question",
                "recipient": "answerer2",
                "subject": "Unanswered",
                "body": "No answer yet.",
            }),
            Some(&a_token),
        );
        assert_eq!(status, 201, "question failed: {body}");

        // A second, broadcast question has no recipient. After the reassignment
        // below, its holder is the same sender agent under B's account, which is
        // the case S4-R5 forbids for ack and answer.
        let broadcast_root = Uuid::new_v4().to_string();
        let (status, body) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/messages"),
            &json!({
                "message_id": broadcast_root.clone(),
                "operation_id": Uuid::new_v4().to_string(),
                "generation": generation,
                "session_id": a_session.clone(),
                "kind": "question",
                "subject": "Broadcast",
                "body": "Any taker?",
            }),
            Some(&a_token),
        );
        assert_eq!(status, 201, "broadcast question failed: {body}");

        ok(
            home_b.path(),
            &["channel", "start", "reassigned", "--profile", "b"],
        );
        wait_sync(home_b.path(), Duration::from_secs(20));
        let workspace_b = private_tempdir();
        let binding_b = ok(
            home_b.path(),
            &[
                "bind",
                workspace_b.path().to_str().expect("workspace b"),
                "--channel",
                "reassigned",
                "--profile",
                "b",
                "--agent",
                "answerer2",
            ],
        )["data"]["binding"]
            .as_str()
            .expect("binding b")
            .to_owned();
        let open_b = thread(home_b.path(), workspace_b.path(), &binding_b, &root_id);
        assert_eq!(open_b["data"]["state"].as_str(), Some("open"));

        // Reassign A's agent to B's account. The thread stays open because the
        // attribution snapshot still names A's account.
        let (status, assigned) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/agents/{requester_agent}/assign"),
            &json!({"operation_id": Uuid::new_v4().to_string(), "account_id": b_account}),
            Some(&admin),
        );
        assert_eq!(status, 200, "reassignment failed: {assigned}");
        let generation = channel_generation(&server, &b_token, &channel_id);
        let new_holder_session = create_session(&server, &b_token, &channel_id, &requester_agent);
        let (status, body) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/messages"),
            &json!({
                "message_id": Uuid::new_v4().to_string(),
                "operation_id": Uuid::new_v4().to_string(),
                "generation": generation,
                "session_id": new_holder_session.clone(),
                "kind": "resolution",
                "reply_to": root_id,
                "body": "not mine",
            }),
            Some(&b_token),
        );
        assert_eq!(status, 403, "the new holder cannot resolve: {body}");
        assert_eq!(body["error"]["code"].as_str(), Some("not_requester"));

        // On the broadcast question the reassigned holder is still the sender
        // agent, whatever its account. It cannot acknowledge or answer its own
        // agent's question (S4-R5) and cannot resolve it (S4-R6).
        for kind in ["ack", "answer"] {
            let (status, body) = post(
                server.address,
                &format!("/v1/channels/{channel_id}/messages"),
                &json!({
                    "message_id": Uuid::new_v4().to_string(),
                    "operation_id": Uuid::new_v4().to_string(),
                    "generation": generation,
                    "session_id": new_holder_session.clone(),
                    "kind": kind,
                    "reply_to": broadcast_root.clone(),
                    "body": "",
                }),
                Some(&b_token),
            );
            assert_eq!(
                status, 403,
                "{kind} from the reassigned holder must be refused: {body}"
            );
            assert_eq!(body["error"]["code"].as_str(), Some("not_requester"));
        }
        let (status, body) = post(
            server.address,
            &format!("/v1/channels/{channel_id}/messages"),
            &json!({
                "message_id": Uuid::new_v4().to_string(),
                "operation_id": Uuid::new_v4().to_string(),
                "generation": generation,
                "session_id": new_holder_session.clone(),
                "kind": "resolution",
                "reply_to": broadcast_root.clone(),
                "body": "not mine",
            }),
            Some(&b_token),
        );
        assert_eq!(
            status, 403,
            "the reassigned holder cannot resolve the broadcast question: {body}"
        );
        assert_eq!(body["error"]["code"].as_str(), Some("not_requester"));

        // Every refusal wrote nothing: the broadcast thread still holds only
        // the root question, so its derived state stays open.
        let (status, events) = get(
            server.address,
            &format!("/v1/channels/{channel_id}/events"),
            Some(&b_token),
        );
        assert_eq!(status, 200, "events failed: {events}");
        let broadcast_messages: Vec<&Value> = events["events"]
            .as_array()
            .expect("events")
            .iter()
            .filter(|event| event["kind"].as_str() == Some("message_published"))
            .filter(|event| event["message"]["thread_id"].as_str() == Some(broadcast_root.as_str()))
            .collect();
        assert_eq!(
            broadcast_messages.len(),
            1,
            "the refused replies wrote nothing: {events}"
        );
        assert_eq!(
            broadcast_messages[0]["message"]["kind"].as_str(),
            Some("question")
        );

        daemon_b = restart(home_b.path(), daemon_b);
        let open_b = thread(home_b.path(), workspace_b.path(), &binding_b, &root_id);
        assert_eq!(open_b["data"]["state"].as_str(), Some("open"));

        stop_daemon(home_b.path(), daemon_b);
        let _ = server.stop_gracefully();
    }
}
