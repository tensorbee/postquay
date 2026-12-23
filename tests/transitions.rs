//! F-035 transfer previews and proposals at the daemon boundary.
//!
//! The local-channel test runs on every platform and proves the daemon fails
//! closed rather than simulating a server proposal. The remote acceptance test
//! runs only inside a disposable Secret Service against the real `postquay
//! serve` binary and the synthetic OIDC issuer; it never touches a real
//! provider, keyring or channel. macOS and Windows native acceptance is
//! deferred to F-065.

mod support;

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!("pq-trans-{}-{}", std::process::id(), &id[..8]));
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
    let all = session_args(binding, args);
    run_stdin(home, cwd, &all, input)
}

#[test]
fn a_local_channel_refuses_previews_proposals_and_operator_overrides() {
    let home = home();
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let guard = start(&home);

    ok(&home, &["channel", "create", "local", "--agent", "infra"]);
    ok(&home, &["channel", "start", "local"]);
    let binding = bind(&home, &workspace, "local", "infra");
    let target = Uuid::new_v4().to_string();
    let preview = Uuid::new_v4().to_string();
    let proposal = Uuid::new_v4().to_string();

    let preview_body = serde_json::json!({
        "action": "request",
        "target_agent_id": target,
        "include_coordinator": true,
    })
    .to_string();
    let output = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "transition-preview", "--stdin", "--json"],
        preview_body.as_bytes(),
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unsupported")
    );

    let apply_body = serde_json::json!({
        "action": "accept",
        "preview_id": preview,
        "proposal_id": proposal,
    })
    .to_string();
    let output = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "transition", "--stdin", "--json"],
        apply_body.as_bytes(),
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unsupported")
    );

    // An override is never an agent action.
    let override_body = serde_json::json!({
        "action": "override",
        "target_agent_id": target,
        "include_coordinator": true,
    })
    .to_string();
    let output = session_run_stdin(
        &home,
        &workspace,
        &binding,
        &["agent", "transition-preview", "--stdin", "--json"],
        override_body.as_bytes(),
    );
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    // Operator commands are refused inside an approved agent session.
    let output = session_run(
        &home,
        &workspace,
        &binding,
        &[
            "coordination",
            "duty",
            "create",
            "--profile",
            "eng",
            "--channel",
            "local",
            "--name",
            "Release reviewer",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    let output = session_run(
        &home,
        &workspace,
        &binding,
        &[
            "coordination",
            "override",
            "--profile",
            "eng",
            "--channel",
            "local",
            "--preview",
            &preview,
            "--reason",
            "predecessor unavailable",
            "--confirm",
            "OVERRIDE 00000000",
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
    use std::os::unix::fs::PermissionsExt;
    use support::oidc::TestIssuer;
    use support::server::{TestServer, private_tempdir, wait_until_ready};

    const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE_TRANSITIONS";
    const ORG: &str = "77777777-7777-4777-8777-777777777777";
    const TEST_NAME: &str = "acceptance::duty_create_preview_and_apply_through_the_worker";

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
            "the disposable Secret Service transitions flow failed"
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

    #[test]
    fn duty_create_preview_and_apply_through_the_worker() {
        if !enter_disposable() {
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
        let agent_id = channel["data"]["agent_id"]
            .as_str()
            .expect("agent id")
            .to_owned();
        ok(
            state.path(),
            &["channel", "start", "remote", "--profile", "eng"],
        );
        let workspace = private_tempdir();
        let binding = bind(state.path(), workspace.path(), "remote", "infra");

        // The operator creates one named duty through the worker.
        let started = Instant::now();
        let duty = envelope(&run(
            state.path(),
            &[
                "coordination",
                "duty",
                "create",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--name",
                "Release reviewer",
                "--holder",
                &agent_id,
                "--json",
            ],
        ));
        assert_eq!(duty["ok"].as_bool(), Some(true), "{duty}");
        assert_eq!(duty["data"]["revision"].as_i64(), Some(1));
        assert!(duty["data"]["duty_id"].as_str().is_some());
        assert!(duty["data"]["operation_id"].as_str().is_some());

        // A preview for an unknown proposal reaches the server and returns its
        // structured error rather than `unsupported`.
        let proposal = Uuid::new_v4().to_string();
        let body = serde_json::json!({
            "action": "accept",
            "proposal_id": proposal,
        })
        .to_string();
        let preview = envelope(&session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "transition-preview", "--stdin", "--json"],
            body.as_bytes(),
        ));
        assert_eq!(preview["ok"].as_bool(), Some(false), "{preview}");
        assert_eq!(preview["error"]["code"].as_str(), Some("not_found"));

        // Applying an unknown preview is a stale preview, not a local refusal.
        let body = serde_json::json!({
            "action": "request",
            "preview_id": Uuid::new_v4().to_string(),
        })
        .to_string();
        let applied = envelope(&session_run_stdin(
            state.path(),
            workspace.path(),
            &binding,
            &["agent", "transition", "--stdin", "--json"],
            body.as_bytes(),
        ));
        assert_eq!(applied["ok"].as_bool(), Some(false), "{applied}");
        assert_eq!(applied["error"]["code"].as_str(), Some("stale_preview"));
        assert!(
            started.elapsed() < Duration::from_secs(75),
            "deferred budget"
        );

        // Operator commands are refused inside an agent session even though the
        // same route works for the operator.
        let refused = envelope(&session_run(
            state.path(),
            workspace.path(),
            &binding,
            &[
                "coordination",
                "duty",
                "create",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--name",
                "Build lead",
                "--json",
            ],
        ));
        assert_eq!(
            refused["error"]["code"].as_str(),
            Some("operator_forbidden")
        );
        let refused = envelope(&session_run(
            state.path(),
            workspace.path(),
            &binding,
            &[
                "coordination",
                "override",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--preview",
                &Uuid::new_v4().to_string(),
                "--reason",
                "predecessor unavailable",
                "--confirm",
                "OVERRIDE 00000000",
                "--json",
            ],
        ));
        assert_eq!(
            refused["error"]["code"].as_str(),
            Some("operator_forbidden")
        );

        stop(state.path(), guard);
        let _ = server.stop_gracefully();
    }
}
