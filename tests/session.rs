#![cfg(unix)]

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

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

fn home() -> TempHome {
    let id = Uuid::new_v4().to_string();
    TempHome(scratch::dir(format!(
        "pq-session-{}-{}",
        std::process::id(),
        &id[..8]
    )))
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.args(args).env("POSTQUAY_HOME", home);
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home, args).output().expect("run postquay")
}

fn run_in(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    command(home, args)
        .current_dir(cwd)
        .output()
        .expect("run postquay")
}

fn run_stdin(home: &Path, cwd: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = command(home, args)
        .current_dir(cwd)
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

fn bind(home: &Path, path: &Path, channel: &str, agent: &str) -> String {
    let output = run(
        home,
        &[
            "bind",
            path.to_str().unwrap(),
            "--channel",
            channel,
            "--agent",
            agent,
        ],
    );
    assert!(
        output.status.success(),
        "bind failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    envelope(&output)["data"]["binding"]
        .as_str()
        .unwrap()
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

fn session_run_in(home: &Path, cwd: &Path, binding: &str, args: &[&str]) -> Output {
    run_in(home, cwd, &session_args(binding, args))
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

struct ServiceGuard {
    child: Child,
}

impl ServiceGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl std::ops::Deref for ServiceGuard {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl std::ops::DerefMut for ServiceGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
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

fn start(home: &Path) -> ServiceGuard {
    ServiceGuard::new(
        command(home, &["service", "start"])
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
        let value = envelope(&output);
        if value["data"]["state"].as_str() == Some("running") {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready: {value}");
        }
        sleep(Duration::from_millis(25));
    }
}

fn wait_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("service did not exit");
        }
        sleep(Duration::from_millis(25));
    }
}

fn cleanup(home: &Path) {
    let _ = fs::remove_dir_all(home);
}

fn raw_request(home: &Path, value: Value) -> Value {
    let mut stream = UnixStream::connect(home.join("service.sock")).unwrap();
    stream.write_all(value.to_string().as_bytes()).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).unwrap();
    serde_json::from_slice(&buffer).expect("response envelope")
}

fn session_request(capability: &str, command: &str, fields: Value) -> Value {
    let mut object = fields.as_object().cloned().unwrap_or_default();
    object.insert("version".into(), json!(1));
    object.insert("request_id".into(), json!(Uuid::new_v4().to_string()));
    object.insert("command".into(), json!(command));
    object.insert("session".into(), json!(capability));
    Value::Object(object)
}

/// A shell command that prints the capability line inherited on descriptor 3.
/// macOS shared memory can only be mapped, never read, so it needs a helper.
#[cfg(not(target_os = "macos"))]
const PRINT_HANDLE: &str = "cat <&3";
#[cfg(target_os = "macos")]
const PRINT_HANDLE: &str = "python3 -c 'import mmap; print(mmap.mmap(3, 4096, mmap.MAP_SHARED, mmap.PROT_READ)[:].split(bytes([10]))[0].decode())'";

/// Node.js and Python hand only the standard streams to what they start.
#[test]
fn a_session_reaches_commands_of_programs_that_close_the_handle() {
    let home = home();
    let mut service = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);
    let postquay = env!("CARGO_BIN_EXE_postquay");
    let launch = |script: &str| {
        let script = script.replace("PQ", postquay);
        let arguments = ["session", "launch", "--binding", &binding, "--"];
        let mut arguments = arguments.to_vec();
        arguments.extend(["/bin/sh", "-c", &script]);
        let output = run(&home, &arguments);
        String::from_utf8(output.stdout).unwrap()
    };
    let own = launch("exec 3>&-; sh -c '\"PQ\" agent context --json; :'");
    assert!(own.contains("\"agent\":\"infra\""), "{own}");
    // On a busy computer the launcher may take seconds.
    let slow = launch(
        "exec 3>&-; kill -STOP $PPID; (sleep 3; kill -CONT $PPID) & \"PQ\" agent context --json",
    );
    assert!(slow.contains("\"agent\":\"infra\""), "{slow}");
    let operator = launch("exec 3>&-; \"PQ\" channel list");
    assert!(operator.contains("operator_forbidden"), "{operator}");
    let without = launch("exec 3>&-; unset POSTQUAY_SESSION_PID; \"PQ\" agent context --json");
    assert!(without.contains("session_required"), "{without}");

    // The number is no secret. It opens nothing to a program from elsewhere.
    let session = SessionHandle::launch(&home, &binding.to_uppercase(), 60);
    let launcher = session.child.id().to_string();
    let stranger = |arguments: &[&str]| {
        let mut stranger = command(&home, arguments);
        let output = stranger.env("POSTQUAY_SESSION_PID", &launcher).output();
        String::from_utf8(output.unwrap().stdout).unwrap()
    };
    let refused = stranger(&["agent", "context", "--json"]);
    assert!(refused.contains("session_required"), "{refused}");
    // A sandbox that keeps a program from asking does not make it the operator.
    let socket = home.join(format!("r{launcher}"));
    let modes = |mode| fs::set_permissions(&socket, fs::Permissions::from_mode(mode)).unwrap();
    modes(0o000);
    let unanswered = stranger(&["channel", "list", "--all"]);
    modes(0o600);
    assert!(unanswered.contains("operator_forbidden"), "{unanswered}");
    session.finish();
    // The session is over, and so is what it forbade.
    let listed = stranger(&["channel", "list", "--all"]);
    assert!(listed.contains("cleanroom"), "{listed}");
    assert!(!home.join(format!("r{launcher}")).exists());
    let stop = run(&home, &["service", "stop"]);
    assert!(stop.status.success());
    wait_exit(&mut service);
    cleanup(&home);
}

struct SessionHandle {
    child: Child,
    capability: String,
    session_id: String,
    info: String,
}

impl SessionHandle {
    fn launch(home: &Path, binding: &str, ttl_seconds: u64) -> Self {
        struct LaunchGuard(Option<Child>);
        impl Drop for LaunchGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take()
                    && child.try_wait().ok().flatten().is_none()
                {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let ttl = ttl_seconds.to_string();
        let mut guard = LaunchGuard(Some(
            command(
                home,
                &[
                    "session",
                    "launch",
                    "--binding",
                    binding,
                    "--ttl",
                    &ttl,
                    "--",
                    "/bin/sh",
                    "-c",
                    &format!("{PRINT_HANDLE}; read line"),
                ],
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("launch session"),
        ));
        let child = guard.0.as_mut().expect("launched child");

        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut handle = String::new();
        stdout.read_line(&mut handle).expect("read handle");
        let capability = handle
            .trim()
            .strip_prefix("postquay-session-v1:")
            .expect("session handle prefix")
            .to_owned();

        let mut stderr = BufReader::new(child.stderr.take().expect("stderr"));
        let mut info = String::new();
        stderr.read_line(&mut info).expect("read session info");
        let value: Value = serde_json::from_str(&info).expect("session info JSON");
        let session_id = value["session_id"].as_str().expect("session ID").to_owned();

        Self {
            child: guard.0.take().expect("launched child"),
            capability,
            session_id,
            info,
        }
    }

    fn finish(mut self) {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = stdin.write_all(b"\n");
        }
        let _ = self.child.wait();
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn workspace(base: &Path) -> PathBuf {
    let path = base.join("workspace");
    fs::create_dir(&path).unwrap();
    // Bindings store the canonical path; macOS temporary paths are symlinked.
    path.canonicalize().unwrap()
}

fn prepare(home: &Path, channel: &str, agent: &str, root: &Path) -> String {
    assert!(
        run(home, &["channel", "create", channel, "--agent", agent])
            .status
            .success()
    );
    let binding = bind(home, root, channel, agent);
    assert!(run(home, &["channel", "start", channel]).status.success());
    binding
}

#[test]
fn session_launch_validates_binding_ttl_and_program() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);

    let unknown = run(
        &home,
        &[
            "session",
            "launch",
            "--binding",
            &Uuid::new_v4().to_string(),
            "--",
            "true",
        ],
    );
    assert_eq!(unknown.status.code(), Some(3));
    assert_eq!(
        envelope(&unknown)["error"]["code"].as_str(),
        Some("unknown_binding")
    );

    for ttl in ["0", "999999"] {
        let output = run(
            &home,
            &[
                "session",
                "launch",
                "--binding",
                &binding,
                "--ttl",
                ttl,
                "--",
                "true",
            ],
        );
        assert_eq!(output.status.code(), Some(2), "{ttl}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("invalid_ttl")
        );
    }

    let invalid = run(
        &home,
        &["session", "launch", "--binding", "not-a-uuid", "--", "true"],
    );
    assert_eq!(invalid.status.code(), Some(2));
    assert_eq!(
        envelope(&invalid)["error"]["code"].as_str(),
        Some("invalid_binding")
    );

    let missing_program = run(&home, &["session", "launch", "--binding", &binding, "--"]);
    assert_eq!(missing_program.status.code(), Some(2));
    assert_eq!(
        envelope(&missing_program)["error"]["code"].as_str(),
        Some("invalid_session_launch")
    );

    let unknown_session = run(&home, &["session", "revoke", &Uuid::new_v4().to_string()]);
    assert_eq!(unknown_session.status.code(), Some(2));
    assert_eq!(
        envelope(&unknown_session)["error"]["code"].as_str(),
        Some("unknown_session")
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn raw_ipc_requires_a_session_and_rejects_overrides() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let infra_binding = prepare(&home, "cleanroom", "infra", &root);
    let owner_binding = bind(&home, &root, "cleanroom", "owner");
    assert!(owner_binding != infra_binding);

    let missing = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "context",
        }),
    );
    assert_eq!(missing["error"]["code"].as_str(), Some("session_required"));

    let missing_send = raw_request(
        &home,
        json!({
            "version": 1,
            "request_id": Uuid::new_v4().to_string(),
            "command": "send",
            "operation_id": Uuid::new_v4().to_string(),
            "to": "owner",
            "kind": "question",
            "body": "ambient",
        }),
    );
    assert_eq!(
        missing_send["error"]["code"].as_str(),
        Some("session_required")
    );

    let handle = SessionHandle::launch(&home, &infra_binding, 60);
    assert_eq!(handle.capability.len(), 64);
    assert!(!handle.info.contains(&handle.capability));

    let context = raw_request(
        &home,
        session_request(&handle.capability, "context", json!({})),
    );
    assert_eq!(context["ok"].as_bool(), Some(true));
    assert_eq!(
        context["context"]["binding"].as_str(),
        Some(infra_binding.as_str())
    );
    assert_eq!(
        context["context"]["session_id"].as_str(),
        Some(handle.session_id.as_str())
    );
    assert_eq!(context["context"]["account_id"].as_str(), Some("local"));
    assert_eq!(
        context["context"]["username"].as_str(),
        Some("local"),
        "context never reads the OS user"
    );
    assert_eq!(
        context["context"]["hostname"].as_str(),
        Some("unknown"),
        "context never reads the host name"
    );
    // F-049: the grant advertises the bounded wait action and the capability
    // block, so a raw request can discover the shipped surface.
    assert!(
        context["context"]["actions"]
            .as_array()
            .expect("actions")
            .iter()
            .any(|action| action.as_str() == Some("wait")),
        "{context}"
    );
    assert_eq!(context["context"]["protocol"]["minor"].as_u64(), Some(1));
    assert!(
        context["context"]["commands"]
            .as_array()
            .expect("commands")
            .iter()
            .any(|command| command.as_str() == Some("inbox")),
        "{context}"
    );

    for fields in [
        json!({"cwd": root.to_str().unwrap()}),
        json!({"agent": "owner"}),
        json!({"channel": "cleanroom"}),
        json!({"binding": owner_binding}),
        json!({"sender": "owner"}),
    ] {
        let response = raw_request(
            &home,
            session_request(&handle.capability, "context", fields),
        );
        assert_eq!(response["ok"].as_bool(), Some(false));
        assert_eq!(response["error"]["code"].as_str(), Some("invalid_request"));
    }

    let send = raw_request(
        &home,
        session_request(
            &handle.capability,
            "send",
            json!({
                "operation_id": Uuid::new_v4().to_string(),
                "to": "owner",
                "kind": "question",
                "body": "session scoped",
                "cwd": root.to_str().unwrap(),
            }),
        ),
    );
    assert_eq!(send["error"]["code"].as_str(), Some("invalid_request"));

    let operator = raw_request(
        &home,
        session_request(&handle.capability, "status", json!({})),
    );
    assert_eq!(
        operator["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    handle.finish();
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn two_sessions_in_one_checkout_stay_isolated() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);

    let infra_binding = prepare(&home, "cleanroom", "infra", &root);
    let owner_binding = bind(&home, &root, "cleanroom", "owner");
    assert!(
        run(&home, &["channel", "start", "cleanroom"])
            .status
            .success()
    );

    assert!(
        run(&home, &["channel", "create", "payroll", "--agent", "clerk"])
            .status
            .success()
    );
    let clerk_binding = bind(&home, &root, "payroll", "clerk");
    assert!(
        run(&home, &["channel", "start", "payroll"])
            .status
            .success()
    );

    let infra = SessionHandle::launch(&home, &infra_binding, 60);
    let owner = SessionHandle::launch(&home, &owner_binding, 60);
    let clerk = SessionHandle::launch(&home, &clerk_binding, 60);

    for (handle, channel, agent, binding) in [
        (&infra, "cleanroom", "infra", &infra_binding),
        (&owner, "cleanroom", "owner", &owner_binding),
        (&clerk, "payroll", "clerk", &clerk_binding),
    ] {
        let context = raw_request(
            &home,
            session_request(&handle.capability, "context", json!({})),
        );
        assert_eq!(context["ok"].as_bool(), Some(true), "{channel}/{agent}");
        assert_eq!(context["context"]["channel"].as_str(), Some(channel));
        assert_eq!(context["context"]["agent"].as_str(), Some(agent));
        assert_eq!(
            context["context"]["binding"].as_str(),
            Some(binding.as_str())
        );
    }

    let question = raw_request(
        &home,
        session_request(
            &infra.capability,
            "send",
            json!({
                "operation_id": Uuid::new_v4().to_string(),
                "to": "owner",
                "kind": "question",
                "body": "same checkout question",
                "requires_response": true,
            }),
        ),
    );
    assert_eq!(question["ok"].as_bool(), Some(true));

    let owner_inbox = raw_request(
        &home,
        session_request(&owner.capability, "inbox", json!({})),
    );
    assert_eq!(owner_inbox["data"]["count"].as_u64(), Some(1));
    assert_eq!(
        owner_inbox["data"]["messages"][0]["sender"].as_str(),
        Some("infra")
    );
    let attribution = &owner_inbox["data"]["messages"][0]["attribution"];
    assert_eq!(attribution["agent"].as_str(), Some("infra"));
    assert_eq!(attribution["account_id"].as_str(), Some("local"));
    assert_eq!(
        attribution["username"].as_str(),
        Some("local"),
        "a local-only send never records the OS user"
    );
    assert_eq!(
        attribution["hostname"].as_str(),
        Some("unknown"),
        "a local-only send never records the host name"
    );
    let device = attribution["device_id"].as_str().expect("device id");
    assert_eq!(device.len(), 36);
    assert_eq!(Uuid::parse_str(device).expect("uuid").to_string(), device);
    assert_eq!(
        attribution["session_id"].as_str(),
        Some(infra.session_id.as_str())
    );

    let thread_id = question["data"]["thread_id"]
        .as_str()
        .expect("thread id")
        .to_owned();
    let thread = raw_request(
        &home,
        session_request(&owner.capability, "thread", json!({"thread_id": thread_id})),
    );
    assert_eq!(thread["ok"].as_bool(), Some(true));
    let thread_message = &thread["data"]["messages"][0];
    assert_eq!(thread_message["sender"].as_str(), Some("infra"));
    assert_eq!(
        thread_message["attribution"]["account_id"].as_str(),
        Some("local")
    );
    assert_eq!(
        thread_message["attribution"]["hostname"].as_str(),
        Some("unknown")
    );

    let infra_inbox = raw_request(
        &home,
        session_request(&infra.capability, "inbox", json!({})),
    );
    assert_eq!(infra_inbox["data"]["count"].as_u64(), Some(0));

    let clerk_inbox = raw_request(
        &home,
        session_request(&clerk.capability, "inbox", json!({})),
    );
    assert_eq!(clerk_inbox["data"]["count"].as_u64(), Some(0));

    let cross_channel = raw_request(
        &home,
        session_request(
            &infra.capability,
            "send",
            json!({
                "operation_id": Uuid::new_v4().to_string(),
                "to": "clerk",
                "kind": "question",
                "body": "cross channel",
            }),
        ),
    );
    assert_eq!(
        cross_channel["error"]["code"].as_str(),
        Some("unknown_recipient")
    );

    infra.finish();
    owner.finish();
    clerk.finish();
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn session_expiry_and_revocation_fail_closed() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);

    let expiring = SessionHandle::launch(&home, &binding, 5);
    let launched = Instant::now();
    let context = raw_request(
        &home,
        session_request(&expiring.capability, "context", json!({})),
    );
    assert_eq!(context["ok"].as_bool(), Some(true));
    sleep(Duration::from_millis(5_200).saturating_sub(launched.elapsed()));
    let expired = raw_request(
        &home,
        session_request(&expiring.capability, "context", json!({})),
    );
    assert_eq!(expired["error"]["code"].as_str(), Some("session_expired"));
    expiring.finish();

    let revoked = SessionHandle::launch(&home, &binding, 60);
    // An ID typed in capital letters is the same one.
    let typed = revoked.session_id.to_uppercase();
    let revoke = run(&home, &["session", "revoke", &typed]);
    assert!(revoke.status.success());
    assert_eq!(envelope(&revoke)["data"]["changed"].as_bool(), Some(true));
    let response = raw_request(
        &home,
        session_request(&revoked.capability, "context", json!({})),
    );
    assert_eq!(response["error"]["code"].as_str(), Some("session_revoked"));

    let repeat = run(&home, &["session", "revoke", &revoked.session_id]);
    assert!(repeat.status.success());
    assert_eq!(envelope(&repeat)["data"]["changed"].as_bool(), Some(false));
    revoked.finish();

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn restart_invalidates_existing_sessions() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);
    let handle = SessionHandle::launch(&home, &binding, 60);

    let context = raw_request(
        &home,
        session_request(&handle.capability, "context", json!({})),
    );
    assert_eq!(context["ok"].as_bool(), Some(true));

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);

    let mut child = start(&home);
    wait_ready(&home);
    let after_restart = raw_request(
        &home,
        session_request(&handle.capability, "context", json!({})),
    );
    assert_eq!(
        after_restart["error"]["code"].as_str(),
        Some("session_invalid")
    );

    handle.finish();
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn launched_cli_rejects_operator_controls() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);

    let stop = session_run_in(&home, &root, &binding, &["service", "stop"]);
    assert_eq!(stop.status.code(), Some(5));
    assert_eq!(
        envelope(&stop)["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    let status = run(&home, &["service", "status"]);
    assert!(status.status.success());
    assert_eq!(envelope(&status)["data"]["state"].as_str(), Some("running"));

    let create = session_run_in(
        &home,
        &root,
        &binding,
        &["channel", "create", "other", "--agent", "other"],
    );
    assert_eq!(create.status.code(), Some(5));
    assert_eq!(
        envelope(&create)["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn approved_session_runs_the_agent_cli_in_the_pinned_workspace() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);
    bind(&home, &root, "cleanroom", "owner");

    let context = session_run_in(&home, &root, &binding, &["agent", "context", "--json"]);
    assert!(context.status.success());
    let value = envelope(&context);
    assert_eq!(value["context"]["binding"].as_str(), Some(binding.as_str()));
    assert_eq!(value["context"]["channel"].as_str(), Some("cleanroom"));
    assert_eq!(value["context"]["agent"].as_str(), Some("infra"));
    assert!(
        value["context"]["session_expires_in_seconds"]
            .as_u64()
            .is_some()
    );

    let question = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "to": "owner",
        "kind": "question",
        "body": "from the pinned workspace",
    });
    let operation_id = question["operation_id"]
        .as_str()
        .expect("operation id")
        .to_owned();
    let sent = session_run_stdin(
        &home,
        &root,
        &binding,
        &["agent", "send", "--stdin", "--json"],
        question.to_string().as_bytes(),
    );
    assert!(sent.status.success());
    let sent_value = envelope(&sent);
    // A local send stays synchronous: the message, event and receipt commit in
    // one transaction and no server sequence is involved.
    assert_eq!(sent_value["data"]["state"].as_str(), Some("accepted"));
    assert_eq!(
        sent_value["data"]["operation_id"].as_str(),
        Some(operation_id.as_str())
    );
    assert!(
        sent_value["data"]["message_id"]
            .as_str()
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
    );
    assert!(sent_value["data"]["remote_seq"].is_null(), "{sent_value}");
    let receipt = session_run_in(
        &home,
        &root,
        &binding,
        &["agent", "receipt", &operation_id, "--json"],
    );
    assert!(receipt.status.success());
    assert_eq!(
        envelope(&receipt)["data"]["message_id"],
        sent_value["data"]["message_id"]
    );

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn launch_starts_in_the_pinned_root_and_identity_survives_cd() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);
    let outside = home.join("outside");
    fs::create_dir(&outside).unwrap();

    let binary = env!("CARGO_BIN_EXE_postquay");
    let output = run_in(
        &home,
        &outside,
        &[
            "session",
            "launch",
            "--binding",
            &binding,
            "--",
            "/bin/sh",
            "-c",
            "pwd; cd /tmp; \"$1\" agent context --json",
            "sh",
            binary,
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut lines = stdout.lines();
    assert_eq!(lines.next(), Some(root.to_str().unwrap()));
    let value: Value = serde_json::from_str(lines.next().expect("context JSON")).unwrap();
    assert_eq!(value["ok"].as_bool(), Some(true));
    assert_eq!(value["context"]["binding"].as_str(), Some(binding.as_str()));
    assert_eq!(value["context"]["channel"].as_str(), Some("cleanroom"));

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

// Linux's memfd and macOS's unlinked shared-memory object are both seekable,
// so one inherited handle can serve several CLI calls. The macOS native suite
// also runs two commands and a send inside one approved session.
#[test]
fn same_inherited_handle_supports_repeated_cli_calls() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);

    let binary = env!("CARGO_BIN_EXE_postquay");
    let output = run(
        &home,
        &[
            "session",
            "launch",
            "--binding",
            &binding,
            "--",
            "/bin/sh",
            "-c",
            "\"$1\" agent context --json; \"$1\" agent context --json",
            "sh",
            binary,
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2);
    for line in lines {
        let value: Value = serde_json::from_str(line).unwrap();
        assert_eq!(value["ok"].as_bool(), Some(true));
        assert_eq!(value["context"]["binding"].as_str(), Some(binding.as_str()));
    }

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn unrelated_fd_three_is_not_treated_as_a_session() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    prepare(&home, "cleanroom", "infra", &root);

    let fake = home.join("fake-handle");
    fs::write(&fake, format!("postquay-session-v1:{}\n", "a".repeat(64))).unwrap();
    let file = fs::File::open(&fake).unwrap();
    let fd = file.as_raw_fd();
    let mut command = command(&home, &["agent", "context", "--json"]);
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command.output().expect("run postquay");
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("session_required")
    );
    drop(file);

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn raw_session_launch_rejects_malformed_ttl() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);

    for ttl in [json!("bad"), json!(-1), json!(0), json!(86_401)] {
        let response = raw_request(
            &home,
            json!({
                "version": 1,
                "request_id": Uuid::new_v4().to_string(),
                "command": "session_launch",
                "binding_id": &binding,
                "ttl_seconds": ttl,
            }),
        );
        assert_eq!(
            response["error"]["code"].as_str(),
            Some("invalid_ttl"),
            "{ttl}"
        );
    }

    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn stale_generation_fails_closed() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);
    let handle = SessionHandle::launch(&home, &binding, 60);

    let context = raw_request(
        &home,
        session_request(&handle.capability, "context", json!({})),
    );
    assert_eq!(context["ok"].as_bool(), Some(true));

    let db = open_db(home.join("journal.sqlite"));
    db.execute(
        "UPDATE channels SET generation = generation + 1 WHERE name = 'cleanroom'",
        [],
    )
    .unwrap();
    drop(db);

    let stale = raw_request(
        &home,
        session_request(&handle.capability, "context", json!({})),
    );
    assert_eq!(stale["error"]["code"].as_str(), Some("stale_generation"));
    assert_eq!(stale["error"]["retryable"].as_bool(), Some(false));

    handle.finish();
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[test]
fn lost_membership_fails_closed() {
    let home = home();
    let mut child = start(&home);
    wait_ready(&home);
    let root = workspace(&home);
    let binding = prepare(&home, "cleanroom", "infra", &root);
    let handle = SessionHandle::launch(&home, &binding, 60);

    let context = raw_request(
        &home,
        session_request(&handle.capability, "context", json!({})),
    );
    assert_eq!(context["ok"].as_bool(), Some(true));

    let db = open_db(home.join("journal.sqlite"));
    db.pragma_update(None, "foreign_keys", "OFF").unwrap();
    let channel_id: String = db
        .query_row(
            "SELECT channel_id FROM channels WHERE name = 'cleanroom'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let agent_id: String = db
        .query_row(
            "SELECT agent_id FROM bindings WHERE binding_id = ?1",
            [&binding],
            |row| row.get(0),
        )
        .unwrap();
    db.execute(
        "DELETE FROM memberships WHERE channel_id = ?1 AND agent_id = ?2",
        rusqlite::params![channel_id, agent_id],
    )
    .unwrap();
    drop(db);

    let lost = raw_request(
        &home,
        session_request(&handle.capability, "context", json!({})),
    );
    assert_eq!(lost["error"]["code"].as_str(), Some("membership_revoked"));

    handle.finish();
    assert!(run(&home, &["service", "stop"]).status.success());
    wait_exit(&mut child);
    cleanup(&home);
}

#[allow(dead_code)]
fn open_db(path: impl AsRef<std::path::Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}
