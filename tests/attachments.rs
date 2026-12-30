//! Real-daemon attachment acceptance for F-028 on Linux and macOS. The portable
//! unit tests in `src/service.rs`, `src/spool.rs`, `src/file_io.rs` and
//! `src/attachments.rs` cover the same rules on every target.
//!
//! Every state directory, workspace and file is disposable and synthetic. No
//! server, credential or live channel is contacted.

#![cfg(unix)]

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::Value;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    scratch::dir(format!("pq-att-{}-{}", std::process::id(), &id[..8]))
}

fn workspace() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    scratch::dir(format!("pq-ws-{}-{}", std::process::id(), &id[..8]))
}

fn private_home(home: &Path) {
    fs::create_dir_all(home).expect("home");
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).expect("private home");
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.args(args).env("POSTQUAY_HOME", home);
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home, args).output().expect("run postquay")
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

struct ServiceGuard {
    child: Child,
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        let running = match self.child.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => true,
        };
        if running {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn start(home: &Path) -> ServiceGuard {
    let stdout = File::create(home.join("daemon.out")).expect("daemon stdout");
    let stderr = File::create(home.join("daemon.err")).expect("daemon stderr");
    let child = command(home, &["service", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn service");
    ServiceGuard { child }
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

fn stop(home: &Path, mut guard: ServiceGuard) {
    let output = run(home, &["service", "stop"]);
    assert!(
        output.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    wait_exit(&mut guard.child);
}

fn cleanup(home: &Path, workspace: &Path) {
    let _ = fs::remove_dir_all(home);
    let _ = fs::remove_dir_all(workspace);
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

fn session_run_stdin(
    home: &Path,
    cwd: &Path,
    binding: &str,
    args: &[&str],
    input: &[u8],
) -> Output {
    let mut all = vec![
        "session",
        "launch",
        "--binding",
        binding,
        "--",
        env!("CARGO_BIN_EXE_postquay"),
    ];
    all.extend_from_slice(args);
    run_stdin(home, cwd, &all, input)
}

fn local_channel(home: &Path, workspace: &Path) -> (String, String) {
    let created = run(
        home,
        &["channel", "create", "cleanroom", "--agent", "alpha"],
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stdout)
    );
    let started = run(home, &["channel", "start", "cleanroom"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stdout)
    );
    let alpha = bind(home, workspace, "cleanroom", "alpha");
    let beta = bind(home, workspace, "cleanroom", "beta");
    (alpha, beta)
}

fn write_file(root: &Path, relative: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent");
    }
    fs::write(&path, bytes).expect("write");
    path
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn send_payload(operation_id: &str) -> Vec<u8> {
    format!(
        r#"{{"operation_id":"{operation_id}","to":"beta","kind":"question","subject":"evidence","body":"synthetic body"}}"#
    )
    .into_bytes()
}

#[test]
fn a_local_send_and_reply_show_attachment_metadata_and_private_files() {
    let home = home();
    let workspace = workspace();
    private_home(&home);
    fs::create_dir_all(&workspace).expect("workspace");
    let guard = start(&home);
    wait_ready(&home);
    let (alpha, beta) = local_channel(&home, &workspace);

    write_file(&workspace, "Report.txt", &[b'a'; 2048]);
    write_file(&workspace, "docs/notes.txt", b"notes");
    let operation_id = Uuid::new_v4().to_string();
    let send = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &[
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "Report.txt",
            "--attach",
            "docs/notes.txt",
        ],
        &send_payload(&operation_id),
    );
    assert_eq!(
        send.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&send.stdout)
    );
    let sent = envelope(&send);
    assert_eq!(sent["ok"].as_bool(), Some(true), "{sent}");
    assert_eq!(sent["data"]["state"].as_str(), Some("accepted"));
    let thread_id = sent["data"]["thread_id"]
        .as_str()
        .expect("thread id")
        .to_owned();

    let inbox = session_run_stdin(&home, &workspace, &beta, &["agent", "inbox", "--json"], b"");
    assert_eq!(
        inbox.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&inbox.stdout)
    );
    let inbox = envelope(&inbox);
    let messages = inbox["data"]["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1);
    let attachments = messages[0]["attachments"].as_array().expect("attachments");
    assert_eq!(attachments.len(), 2);
    assert_eq!(attachments[0]["file_id"].as_i64(), Some(1));
    assert_eq!(attachments[0]["name"].as_str(), Some("Report.txt"));
    assert_eq!(attachments[0]["size_bytes"].as_u64(), Some(2048));
    assert_eq!(attachments[0]["state"].as_str(), Some("verified"));
    assert_eq!(attachments[0]["error"].as_str(), None);
    assert_eq!(attachments[0]["sha256"].as_str().map(str::len), Some(64));
    assert_eq!(attachments[1]["name"].as_str(), Some("notes.txt"));
    assert_eq!(attachments[1]["size_bytes"].as_u64(), Some(5));

    let thread = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &["agent", "thread", &thread_id, "--json"],
        b"",
    );
    let thread = envelope(&thread);
    assert_eq!(thread["ok"].as_bool(), Some(true), "{thread}");
    assert_eq!(
        thread["data"]["messages"][0]["attachments"]
            .as_array()
            .expect("attachments")
            .len(),
        2
    );

    // The spool directory is owner-only and each copied file is private and
    // non-executable.
    let spool = home.join("spool");
    assert_eq!(mode(&spool), 0o700);
    assert_eq!(mode(&spool.join("tmp")), 0o700);
    let mut seen = 0;
    for entry in fs::read_dir(&spool).expect("spool") {
        let entry = entry.expect("entry");
        if entry.file_name().to_string_lossy() == "tmp" {
            continue;
        }
        let file_mode = mode(&entry.path());
        assert_eq!(file_mode, 0o600, "{}", entry.path().display());
        assert_eq!(file_mode & 0o111, 0, "no execute bit");
        seen += 1;
    }
    assert_eq!(seen, 2);

    // A reply from the recipient carries its own attachment.
    let parent_id = messages[0]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    write_file(&workspace, "Answer.txt", b"second");
    let reply_payload = format!(
        r#"{{"operation_id":"{}","parent_id":"{parent_id}","kind":"answer","subject":"","body":"synthetic answer"}}"#,
        Uuid::new_v4()
    );
    let reply = session_run_stdin(
        &home,
        &workspace,
        &beta,
        &[
            "agent",
            "reply",
            "--stdin",
            "--json",
            "--attach",
            "Answer.txt",
        ],
        reply_payload.as_bytes(),
    );
    assert_eq!(
        reply.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&reply.stdout)
    );
    let reply = envelope(&reply);
    assert_eq!(reply["ok"].as_bool(), Some(true), "{reply}");

    let thread = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &["agent", "thread", &thread_id, "--json"],
        b"",
    );
    let thread = envelope(&thread);
    let messages = thread["data"]["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[1]["attachments"][0]["name"].as_str(),
        Some("Answer.txt")
    );

    // Names and bodies never reach the daemon logs or the journal event payload.
    stop(&home, guard);
    let logs = format!(
        "{}{}",
        fs::read_to_string(home.join("daemon.out")).unwrap_or_default(),
        fs::read_to_string(home.join("daemon.err")).unwrap_or_default()
    );
    assert!(
        !logs.contains("Report.txt"),
        "logs must not contain a file name"
    );
    assert!(
        !logs.contains("notes.txt"),
        "logs must not contain a file name"
    );
    assert!(
        !logs.contains("synthetic body"),
        "logs must not contain a body"
    );
    let connection = open_db(home.join("journal.sqlite"));
    let payloads: Vec<String> = connection
        .prepare("SELECT payload FROM events")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("events")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect");
    for payload in payloads {
        assert!(!payload.contains("Report.txt"));
        assert!(!payload.contains("notes.txt"));
        assert!(!payload.contains("synthetic body"));
    }
    cleanup(&home, &workspace);
}

#[test]
fn escapes_duplicates_and_quota_are_refused_without_a_reference() {
    let home = home();
    let workspace = workspace();
    private_home(&home);
    fs::create_dir_all(&workspace).expect("workspace");
    let guard = start(&home);
    wait_ready(&home);
    let (alpha, _beta) = local_channel(&home, &workspace);
    write_file(&workspace, "Report.txt", b"report");
    write_file(&workspace, "report.TXT", b"report");
    write_file(&workspace, "notes.txt", b"notes");

    let outside = scratch::dir(format!(
        "pq-out-{}-{}",
        std::process::id(),
        &Uuid::new_v4().to_string()[..8]
    ));
    fs::create_dir_all(&outside).expect("outside");
    let secret = write_file(&outside, "secret.txt", b"secret");
    std::os::unix::fs::symlink(&secret, workspace.join("link.txt")).expect("symlink");
    let fifo = workspace.join("pipe.txt");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo")
            .success()
    );

    for attachments in [
        vec!["../escape"],
        vec!["/etc/passwd"],
        vec!["Report.txt", "report.TXT"],
        vec!["link.txt"],
        vec!["pipe.txt"],
        vec!["missing.txt"],
    ] {
        let mut args = vec!["agent", "send", "--stdin", "--json"];
        for attachment in &attachments {
            args.push("--attach");
            args.push(attachment);
        }
        let output = session_run_stdin(
            &home,
            &workspace,
            &alpha,
            &args,
            &send_payload(&Uuid::new_v4().to_string()),
        );
        assert_eq!(output.status.code(), Some(2), "{attachments:?}");
        let value = envelope(&output);
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("invalid_attachment_name"),
            "{attachments:?}"
        );
        assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    }

    let connection = open_db(home.join("journal.sqlite"));
    let spool_rows: i64 = connection
        .query_row("SELECT count(*) FROM spool_files", [], |row| row.get(0))
        .expect("count");
    assert_eq!(spool_rows, 0);
    let messages: i64 = connection
        .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
        .expect("count");
    assert_eq!(messages, 0);

    // A scope already at its bound refuses before opening the source.
    let channel_id: String = connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = 'cleanroom' AND profile_id IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("channel");
    connection
        .execute(
            "INSERT INTO spool_files
             (spool_id, channel_id, profile_id, name, size_bytes, sha256,
              state, created_at, staged_at)
             VALUES (?1, ?2, NULL, 'Existing.bin', ?3, ?4, 'staged',
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                channel_id,
                4i64 * 1024 * 1024 * 1024,
                "a".repeat(64),
            ],
        )
        .expect("scope filler");
    drop(connection);

    let quota = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &[
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "Report.txt",
        ],
        &send_payload(&Uuid::new_v4().to_string()),
    );
    assert_eq!(quota.status.code(), Some(2));
    let quota = envelope(&quota);
    assert_eq!(
        quota["error"]["code"].as_str(),
        Some("attachment_quota_exceeded")
    );

    stop(&home, guard);
    cleanup(&home, &workspace);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn interrupted_staging_and_orphan_files_are_swept_on_start() {
    let home = home();
    let workspace = workspace();
    private_home(&home);
    fs::create_dir_all(&workspace).expect("workspace");
    let guard = start(&home);
    wait_ready(&home);
    let _ = local_channel(&home, &workspace);
    stop(&home, guard);

    let connection = open_db(home.join("journal.sqlite"));
    let channel_id: String = connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = 'cleanroom' AND profile_id IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("channel");
    let spool = home.join("spool");
    let temp = spool.join("tmp");
    fs::create_dir_all(&temp).expect("temp");
    let pending_id = Uuid::new_v4().to_string();
    let orphan_id = Uuid::new_v4().to_string();
    fs::write(temp.join(format!("{pending_id}.tmp")), b"partial").expect("temp file");
    fs::write(spool.join(&pending_id), b"partial").expect("final file");
    fs::write(spool.join(&orphan_id), b"orphan").expect("orphan");
    connection
        .execute(
            "INSERT INTO spool_files
             (spool_id, channel_id, profile_id, name, size_bytes, sha256,
              state, created_at, staged_at)
             VALUES (?1, ?2, NULL, 'Interrupted.bin', 7, ?3, 'pending',
                     '2000-01-01T00:00:00Z', NULL)",
            rusqlite::params![pending_id, channel_id, "b".repeat(64)],
        )
        .expect("pending row");
    drop(connection);

    let guard = start(&home);
    wait_ready(&home);
    let connection = open_db(home.join("journal.sqlite"));
    let rows: i64 = connection
        .query_row(
            "SELECT count(*) FROM spool_files WHERE spool_id = ?1",
            rusqlite::params![pending_id],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(rows, 0, "the pending row is swept");
    assert!(!temp.join(format!("{pending_id}.tmp")).exists());
    assert!(!spool.join(&pending_id).exists());
    assert!(!spool.join(&orphan_id).exists(), "an unknown file is swept");

    stop(&home, guard);
    cleanup(&home, &workspace);
}

#[test]
fn a_large_copy_does_not_block_status_inbox_or_a_second_send() {
    let home = home();
    let workspace = workspace();
    private_home(&home);
    fs::create_dir_all(&workspace).expect("workspace");
    let guard = start(&home);
    wait_ready(&home);
    let (alpha, beta) = local_channel(&home, &workspace);

    let large = workspace.join("Large.bin");
    let file = File::create(&large).expect("large file");
    file.set_len(256 * 1024 * 1024).expect("size");
    write_file(&workspace, "Small.txt", b"small");

    let large_home = home.clone();
    let large_workspace = workspace.clone();
    let large_binding = alpha.clone();
    let large_payload = send_payload(&Uuid::new_v4().to_string());
    let large_send = std::thread::spawn(move || {
        session_run_stdin(
            &large_home,
            &large_workspace,
            &large_binding,
            &[
                "agent",
                "send",
                "--stdin",
                "--json",
                "--attach",
                "Large.bin",
            ],
            &large_payload,
        )
    });

    // Wait until the copy has started, then prove other IPC still answers.
    let spool_tmp = home.join("spool").join("tmp");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !fs::read_dir(&spool_tmp)
        .map(|entries| entries.count() > 0)
        .unwrap_or(false)
        && Instant::now() < deadline
    {
        sleep(Duration::from_millis(5));
    }
    assert!(Instant::now() < deadline, "the copy never started");

    let started = Instant::now();
    let status = run(&home, &["service", "status"]);
    assert!(status.status.success());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "status took {:?} during a 256 MiB copy",
        started.elapsed()
    );

    let started = Instant::now();
    let inbox = session_run_stdin(&home, &workspace, &beta, &["agent", "inbox", "--json"], b"");
    assert_eq!(inbox.status.code(), Some(0));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "inbox took {:?} during a 256 MiB copy",
        started.elapsed()
    );

    let started = Instant::now();
    let small = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &[
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "Small.txt",
        ],
        &send_payload(&Uuid::new_v4().to_string()),
    );
    assert_eq!(small.status.code(), Some(0));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a second send took {:?} during a 256 MiB copy",
        started.elapsed()
    );

    // The file pool never holds a journal write transaction across the copy:
    // another connection can take an immediate write lock promptly.
    let connection = rusqlite::Connection::open(home.join("journal.sqlite")).expect("journal");
    connection
        .busy_timeout(Duration::from_secs(2))
        .expect("busy timeout");
    connection
        .execute_batch("BEGIN IMMEDIATE; SELECT count(*) FROM messages; COMMIT;")
        .expect("no long journal transaction is held during the copy");
    assert!(!large_send.is_finished(), "the copy was over too soon");

    let large = large_send.join().expect("large send");
    assert_eq!(
        large.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&large.stdout)
    );
    let large = envelope(&large);
    assert_eq!(large["ok"].as_bool(), Some(true), "{large}");

    stop(&home, guard);
    cleanup(&home, &workspace);
}

#[test]
fn a_local_attachment_is_rehashed_and_gates_evidence_based_resolution() {
    let home = home();
    let workspace = workspace();
    private_home(&home);
    fs::create_dir_all(&workspace).expect("workspace");
    let guard = start(&home);
    wait_ready(&home);
    let (alpha, beta) = local_channel(&home, &workspace);

    write_file(&workspace, "Evidence.txt", b"evidence bytes");
    let send = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &[
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "Evidence.txt",
        ],
        &send_payload(&Uuid::new_v4().to_string()),
    );
    assert_eq!(
        send.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&send.stdout)
    );
    let sent = envelope(&send);
    let root_id = sent["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    let thread_id = sent["data"]["thread_id"]
        .as_str()
        .expect("thread id")
        .to_owned();

    // The verified local reference is returned without a network call.
    let reference = session_run_stdin(
        &home,
        &workspace,
        &beta,
        &["agent", "attachment", &root_id, "1", "--json"],
        b"",
    );
    assert_eq!(
        reference.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&reference.stdout)
    );
    let reference = envelope(&reference);
    assert_eq!(reference["data"]["state"].as_str(), Some("verified"));
    assert_eq!(reference["data"]["file_id"].as_i64(), Some(1));
    let path = PathBuf::from(reference["data"]["path"].as_str().expect("path"));

    // The recipient answers so the requester may resolve.
    let answer = session_run_stdin(
        &home,
        &workspace,
        &beta,
        &["agent", "reply", "--stdin", "--json"],
        format!(
            r#"{{"operation_id":"{}","parent_id":"{root_id}","kind":"answer","subject":"","body":"synthetic answer"}}"#,
            Uuid::new_v4()
        )
        .as_bytes(),
    );
    assert_eq!(
        answer.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&answer.stdout)
    );
    let answer = envelope(&answer);
    let answer_id = answer["data"]["message_id"]
        .as_str()
        .expect("answer id")
        .to_owned();

    let resolution = |evidence: &str| {
        format!(
            r#"{{"operation_id":"{}","parent_id":"{answer_id}","body":"done","evidence":{evidence}}}"#,
            Uuid::new_v4()
        )
    };

    // A corrupt spool file is refused by the explicit reference and by the
    // evidence gate before any commit.
    let mut bytes = fs::read(&path).expect("read spool");
    bytes[0] ^= 0xff;
    fs::write(&path, &bytes).expect("corrupt spool");
    let reference = session_run_stdin(
        &home,
        &workspace,
        &beta,
        &["agent", "attachment", &root_id, "1", "--json"],
        b"",
    );
    assert_eq!(reference.status.code(), Some(2));
    assert_eq!(
        envelope(&reference)["error"]["code"].as_str(),
        Some("attachment_not_verified")
    );
    let refused = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &["agent", "resolve", "--stdin", "--json"],
        resolution(&format!(r#"[{{"message_id":"{root_id}","file_id":1}}]"#)).as_bytes(),
    );
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        envelope(&refused)["error"]["code"].as_str(),
        Some("evidence_unverified")
    );

    // Restoring the bytes allows the same evidence to commit.
    fs::write(&path, b"evidence bytes").expect("restore spool");
    let reference = session_run_stdin(
        &home,
        &workspace,
        &beta,
        &["agent", "attachment", &root_id, "1", "--json"],
        b"",
    );
    assert_eq!(reference.status.code(), Some(0));
    let resolved = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &["agent", "resolve", "--stdin", "--json"],
        resolution(&format!(r#"[{{"message_id":"{root_id}","file_id":1}}]"#)).as_bytes(),
    );
    assert_eq!(
        resolved.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&resolved.stdout)
    );
    let resolved = envelope(&resolved);
    assert_eq!(resolved["data"]["kind"].as_str(), Some("resolution"));

    // The resolution event records the explicit evidence and the verification
    // time without adding a schema column.
    let connection = open_db(home.join("journal.sqlite"));
    let payload: String = connection
        .query_row(
            "SELECT payload FROM events WHERE kind = 'message_published'
             ORDER BY sequence DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("resolution event");
    assert!(payload.contains("evidence"), "{payload}");
    assert!(payload.contains("evidence_verified_at"), "{payload}");
    assert!(payload.contains(&root_id), "{payload}");

    // A reference to an unknown file ID is invalid payload.
    let invalid = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &["agent", "resolve", "--stdin", "--json"],
        resolution(&format!(r#"[{{"message_id":"{root_id}","file_id":99}}]"#)).as_bytes(),
    );
    assert_eq!(invalid.status.code(), Some(2));
    assert_eq!(
        envelope(&invalid)["error"]["code"].as_str(),
        Some("invalid_payload")
    );

    // The thread reads the resolution with its evidence in the event.
    let thread = session_run_stdin(
        &home,
        &workspace,
        &alpha,
        &["agent", "thread", &thread_id, "--json"],
        b"",
    );
    let thread = envelope(&thread);
    assert_eq!(thread["ok"].as_bool(), Some(true), "{thread}");
    let messages = thread["data"]["messages"].as_array().expect("messages");
    assert_eq!(
        messages
            .iter()
            .filter(|message| message["kind"].as_str() == Some("resolution"))
            .count(),
        1
    );

    stop(&home, guard);
    cleanup(&home, &workspace);
}

#[allow(dead_code)]
fn open_db(path: impl AsRef<std::path::Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}
