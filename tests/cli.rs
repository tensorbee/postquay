#[path = "support/scratch.rs"]
mod scratch;

use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[cfg(unix)]
#[path = "support/terminal.rs"]
mod terminal;

fn postquay(args: &[&str]) -> Output {
    let home = scratch::dir(format!("pq-cli-{}", Uuid::new_v4()));
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run the postquay binary")
}

/// Run from a disposable working directory so no command ever targets this
/// repository (S9-R4).
fn postquay_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .current_dir(dir)
        .env("POSTQUAY_HOME", dir.join(".pq-home"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run the postquay binary")
}

fn postquay_stdin(args: &[&str], input: &[u8]) -> Output {
    let home = scratch::dir(format!("pq-cli-{}", Uuid::new_v4()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the postquay binary");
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
    child
        .wait_with_output()
        .expect("wait for the postquay binary")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn assert_uuid(value: &Value) {
    let id = value["request_id"].as_str().expect("request_id string");
    Uuid::parse_str(id).expect("request_id is a UUID");
}

#[test]
fn help_lists_supported_commands_and_requires_explicit_demo() {
    let output = postquay(&["--help"]);

    assert_eq!(output.status.code(), Some(0));
    let help = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert!(help.contains("postquay demo"));
    assert!(help.contains("postquay tui"));
    assert!(help.contains("postquay agent <command> --json"));
    assert!(help.contains("postquay agent send --stdin --json"));
    assert!(help.contains("postquay agent reply --stdin --json"));
    assert!(help.contains("--attach PATH"));
    assert!(help.contains("postquay agent inbox [--open] [--limit N] [--cursor C] --json"));
    assert!(help.contains("postquay agent wait [--timeout SECS] [--after-seq N] --json"));
    assert!(help.contains("postquay agent thread ID [--cursor C] --json"));
    assert!(help.contains("postquay agent receipt OPERATION_ID --json"));
    assert!(help.contains("postquay agent attachment MESSAGE_ID FILE_ID --json"));
    assert!(help.contains("postquay session launch --binding BINDING_UUID"));
    assert!(help.contains("postquay session revoke SESSION_ID"));
    assert!(help.contains("postquay --version"));
    assert!(help.contains("postquay self verify"));
    assert!(help.contains("postquay self snapshot"));
    assert!(help.contains("postquay self update --check"));
    assert!(help.contains("postquay self update [--version V]"));
    assert!(help.contains("postquay self rollback"));
    assert!(help.contains("postquay uninstall"));
    assert!(help.contains("postquay serve --config PATH"));
    assert!(help.contains("--check-config"));
    assert!(help.contains("postquay backup create --config PATH --output DIR"));
    assert!(help.contains("postquay backup restore --config PATH --set DIR"));
    assert!(help.contains("postquay backup deletions --config PATH --out FILE"));
    assert!(help.contains("--deletions PATH"));
    assert!(help.contains("--no-independent-deletions"));
    assert!(help.contains("postquay channel account-leave"));
    assert!(help.contains("postquay history preview --channel NAME_OR_ID"));
    assert!(help.contains("postquay history apply --preview PREVIEW_ID --json"));
    assert!(help.contains("postquay history retrieve --channel NAME_OR_ID --thread THREAD_ID"));
    assert!(help.contains("--scope local|server"));
    assert!(help.contains("--older-than AGE"));
    assert!(help.contains("--transfer-admin-to AGENT_ID"));
    assert!(help.contains("--encrypt-to RECIPIENT"));
    assert!(help.contains("--decrypt-with IDENTITY"));
    assert!(help.contains("session_required"));
    assert!(help.contains("wait"));
    assert!(!help.contains("postquay [tui]"));
    assert!(output.stderr.is_empty());
}

#[test]
fn serve_refuses_an_unreadable_config_and_extra_words() {
    let output = postquay(&["serve", "--config", "/nonexistent/server.toml"]);

    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["ok"].as_bool(), Some(false));
    assert_eq!(value["error"]["code"].as_str(), Some("config_unreadable"));
    assert!(output.stderr.is_empty());

    let output = postquay(&["serve", "--config", "/tmp/server.toml", "extra"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unsupported_command")
    );
}

#[test]
fn backup_commands_fail_closed_without_a_configuration() {
    let missing = postquay(&["backup"]);
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(
        envelope(&missing)["error"]["code"].as_str(),
        Some("missing_command")
    );

    let create = postquay(&["backup", "create", "--config", "/tmp/server.toml"]);
    assert_eq!(create.status.code(), Some(2));
    assert_eq!(
        envelope(&create)["error"]["code"].as_str(),
        Some("invalid_backup_arguments")
    );

    let restore = postquay(&["backup", "restore", "--set", "/tmp/backup-set"]);
    assert_eq!(restore.status.code(), Some(2));
    assert_eq!(
        envelope(&restore)["error"]["code"].as_str(),
        Some("invalid_backup_arguments")
    );

    let unknown = postquay(&["backup", "verify"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(
        envelope(&unknown)["error"]["code"].as_str(),
        Some("unsupported_command")
    );

    // A missing configuration is reported without creating a set or sample data.
    let output_dir = scratch::dir(format!("pq-backup-{}", Uuid::new_v4()));
    let missing_config = postquay(&[
        "backup",
        "create",
        "--config",
        "/nonexistent/postquay-server.toml",
        "--output",
        output_dir.to_str().expect("output path"),
        "--json",
    ]);
    assert_eq!(missing_config.status.code(), Some(2));
    assert_eq!(
        envelope(&missing_config)["error"]["code"].as_str(),
        Some("config_unreadable")
    );
    assert!(!output_dir.exists(), "no backup set is created");
    assert!(missing_config.stderr.is_empty());
}

#[test]
fn bare_invocation_is_a_structured_error_not_the_demo() {
    let output = postquay(&[]);

    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["version"].as_u64(), Some(1));
    assert_eq!(value["ok"].as_bool(), Some(false));
    assert_eq!(value["error"]["code"].as_str(), Some("missing_command"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert_uuid(&value);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("cleanroom"));
}

#[test]
fn unknown_operations_fail_closed_without_sample_data() {
    let output = postquay(&["channel", "list"]);

    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["version"].as_u64(), Some(1));
    assert_eq!(value["ok"].as_bool(), Some(false));
    assert_eq!(value["error"]["code"].as_str(), Some("unsupported_command"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert_uuid(&value);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SANDBOX"));
}

#[test]
fn agent_operations_require_an_approved_session() {
    let missing_json = postquay(&["agent", "context"]);

    assert_eq!(missing_json.status.code(), Some(2));
    let value = envelope(&missing_json);
    assert_eq!(value["error"]["code"].as_str(), Some("json_required"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert_uuid(&value);

    let context = postquay(&["agent", "context", "--json"]);
    assert_session_required(&context, "context");

    let inbox = postquay(&["agent", "inbox", "--json"]);
    assert_session_required(&inbox, "inbox");

    let thread_id = Uuid::new_v4().to_string();
    let thread = postquay(&["agent", "thread", &thread_id, "--json"]);
    assert_session_required(&thread, "thread");

    let operation_id = Uuid::new_v4().to_string();
    let receipt = postquay(&["agent", "receipt", &operation_id, "--json"]);
    assert_session_required(&receipt, "receipt");

    for operation in ["send", "reply"] {
        let output = postquay(&["agent", operation, "--json"]);
        assert_eq!(output.status.code(), Some(2), "{operation}");
        let value = envelope(&output);
        assert_eq!(value["error"]["code"].as_str(), Some("stdin_required"));

        let output = postquay_stdin(&["agent", operation, "--stdin", "--json"], b"");
        assert_eq!(output.status.code(), Some(2), "{operation}");
        let value = envelope(&output);
        assert_eq!(value["error"]["code"].as_str(), Some("invalid_payload"));

        let payload = if operation == "send" {
            format!(
                r#"{{"operation_id":"{}","kind":"question","body":"hello","to":"owner"}}"#,
                Uuid::new_v4()
            )
        } else {
            format!(
                r#"{{"operation_id":"{}","parent_id":"{}","kind":"answer","body":"hello"}}"#,
                Uuid::new_v4(),
                Uuid::new_v4()
            )
        };
        let output = postquay_stdin(
            &["agent", operation, "--stdin", "--json"],
            payload.as_bytes(),
        );
        assert_session_required(&output, operation);
    }

    let wait = postquay(&["agent", "wait", "--json"]);
    assert_session_required(&wait, "wait");
    let wait = postquay(&[
        "agent",
        "wait",
        "--timeout",
        "5",
        "--after-seq",
        "0",
        "--json",
    ]);
    assert_session_required(&wait, "wait");
}

fn assert_session_required(output: &Output, operation: &str) {
    let value = envelope(output);
    assert_eq!(value["version"].as_u64(), Some(1), "{operation}");
    assert_eq!(value["ok"].as_bool(), Some(false), "{operation}");
    assert_eq!(output.status.code(), Some(5), "{operation}");
    assert_eq!(
        value["error"]["code"].as_str(),
        Some("session_required"),
        "{operation}"
    );
    assert_eq!(
        value["error"]["retryable"].as_bool(),
        Some(false),
        "{operation}"
    );
    assert_uuid(&value);
}

#[test]
fn channel_account_leave_requires_a_terminal_confirmation_or_yes() {
    let output = postquay(&[
        "channel",
        "account-leave",
        "--profile",
        "ops",
        "--channel",
        "pilot",
        "--json",
    ]);
    let value = envelope(&output);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        value["error"]["code"].as_str(),
        Some("confirmation_required")
    );
    assert!(output.stderr.is_empty() || String::from_utf8_lossy(&output.stderr).contains("Leave"));
    assert_uuid(&value);
}

#[test]
fn detach_refuses_keep_held_with_discard_pending_before_any_work() {
    // The two switches are exclusive choices. The route refuses the pair as
    // `invalid_request` (exit 2) before dispatch, so no journal or spool work
    // can run and no confirmation prompt is reached.
    let home = scratch::dir(format!("pq-cli-detach-{}", Uuid::new_v4()));
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "channel",
            "detach",
            "--profile",
            "eng",
            "--channel",
            "remote",
            "--keep-held",
            "--discard-pending",
            "--json",
        ])
        .env("POSTQUAY_HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run the postquay binary");
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("invalid_request"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert_uuid(&value);
    assert!(
        !home.join("journal.sqlite").exists(),
        "the refused detach creates no journal"
    );
}

#[test]
fn unknown_agent_operation_is_unsupported() {
    let output = postquay(&["agent", "frobnicate", "--json"]);

    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("unsupported_command"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert_uuid(&value);
}

#[test]
fn error_descriptions_do_not_echo_raw_command_or_operation() {
    let cases: [(&[&str], &str, &str); 3] = [
        (&["secret-command"], "secret-command", "unsupported_command"),
        (
            &["agent", "secret-operation", "--json"],
            "secret-operation",
            "unsupported_command",
        ),
        (
            &["agent", "secret-operation"],
            "secret-operation",
            "unsupported_command",
        ),
    ];

    for (args, raw, code) in cases {
        let output = postquay(args);
        let value = envelope(&output);
        assert_eq!(value["error"]["code"].as_str(), Some(code));
        let description = value["error"]["description"]
            .as_str()
            .expect("description string");
        assert!(!description.contains(raw), "{description}");
        assert_uuid(&value);
    }
}

#[test]
fn live_tui_requires_an_interactive_terminal_and_opens_no_sample_data() {
    let output = postquay(&["tui"]);

    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("tui_required"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert_uuid(&value);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SANDBOX"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("cleanroom"));
}

#[test]
fn demo_requires_an_interactive_terminal_and_opens_no_sample_data() {
    let output = postquay(&["demo"]);

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("interactive terminal"));
    assert!(output.stdout.is_empty());
}

#[test]
fn attachment_arguments_are_parsed_and_unsafe_paths_are_refused() {
    let payload = format!(
        r#"{{"operation_id":"{}","kind":"question","body":"hello","to":"owner"}}"#,
        Uuid::new_v4()
    );

    // A repeatable flag is accepted; without a session it stops at the
    // documented session boundary rather than a usage error.
    let output = postquay_stdin(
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
        payload.as_bytes(),
    );
    assert_session_required(&output, "send");

    // A missing flag value, an absolute path, a traversal and an ambiguous
    // portable name are usage errors before dispatch.
    for args in [
        vec!["agent", "send", "--stdin", "--json", "--attach"],
        vec![
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "/etc/passwd",
        ],
        vec![
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "../escape",
        ],
        vec![
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "Report.txt",
            "--attach",
            "report.TXT",
        ],
        vec!["agent", "reply", "--stdin", "--json", "--attach", "CON"],
    ] {
        let output = postquay_stdin(&args, payload.as_bytes());
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let value = envelope(&output);
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("invalid_attachment_name"),
            "{args:?}"
        );
        assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
        assert_uuid(&value);
    }

    // The JSON list merges with the flags; duplicate names across both are
    // refused before dispatch.
    let payload = format!(
        r#"{{"operation_id":"{}","kind":"question","body":"hello","to":"owner","attachments":["notes.txt"]}}"#,
        Uuid::new_v4()
    );
    let output = postquay_stdin(
        &[
            "agent",
            "send",
            "--stdin",
            "--json",
            "--attach",
            "notes.txt",
        ],
        payload.as_bytes(),
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_attachment_name")
    );
}

#[test]
fn reserved_stdin_fields_are_rejected_before_dispatch() {
    for field in [
        "version",
        "request_id",
        "command",
        "cwd",
        "session",
        "agent",
        "channel",
        "binding",
        "sender",
        "from",
    ] {
        let payload = format!(
            r#"{{"operation_id":"{}","to":"owner","kind":"question","body":"hello","{}":"x"}}"#,
            Uuid::new_v4(),
            field
        );
        let output = postquay_stdin(&["agent", "send", "--stdin", "--json"], payload.as_bytes());
        assert_eq!(output.status.code(), Some(2), "{field}");
        let value = envelope(&output);
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("reserved_field"),
            "{field}"
        );
        assert_eq!(
            value["error"]["retryable"].as_bool(),
            Some(false),
            "{field}"
        );
        assert_uuid(&value);
    }
}

#[test]
fn attachment_command_arguments_are_validated_before_dispatch() {
    let message_id = Uuid::new_v4().to_string();
    let output = postquay(&["agent", "attachment", &message_id, "1", "--json"]);
    assert_session_required(&output, "attachment");

    for args in [
        vec!["agent", "attachment", "not-a-uuid", "1", "--json"],
        vec!["agent", "attachment", &message_id, "0", "--json"],
        vec!["agent", "attachment", &message_id, "17", "--json"],
        vec!["agent", "attachment", &message_id, "x", "--json"],
    ] {
        let output = postquay(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let value = envelope(&output);
        assert_eq!(value["error"]["code"].as_str(), Some("invalid_payload"));
        assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
        assert_uuid(&value);
    }
}

fn check_report(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid check-config report {stdout:?}: {error}"))
}

#[test]
fn serve_check_config_requires_a_config_and_reports_config_errors() {
    let output = postquay(&["serve", "--check-config"]);
    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("missing_config"));

    let output = postquay(&[
        "serve",
        "--config",
        "/tmp/absent-postquay.toml",
        "--check-config",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let report = check_report(&output);
    assert_eq!(report["ok"].as_bool(), Some(false));
    let config = report["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|item| item["name"].as_str() == Some("config"))
        .expect("config check");
    assert_eq!(config["code"].as_str(), Some("config_unreadable"));
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("\"ready\":true"),
        "the diagnostic must not print a readiness line"
    );
}

#[test]
fn serve_check_config_accepts_the_flag_in_either_order() {
    let output = postquay(&[
        "serve",
        "--check-config",
        "--config",
        "/tmp/absent-postquay.toml",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let report = check_report(&output);
    assert_eq!(
        report["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .find(|item| item["name"].as_str() == Some("config"))
            .expect("config check")["code"]
            .as_str(),
        Some("config_unreadable")
    );

    for arguments in [
        &[
            "serve",
            "--config",
            "/tmp/a.toml",
            "--check-config",
            "extra",
        ][..],
        &[
            "serve",
            "--config",
            "/tmp/a.toml",
            "--check-config",
            "--check-config",
        ][..],
        &[
            "serve",
            "--config",
            "/tmp/a.toml",
            "--config",
            "/tmp/b.toml",
        ][..],
    ] {
        let output = postquay(arguments);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("unsupported_command"),
            "{arguments:?}"
        );
    }
}

#[test]
fn history_preview_requires_json_and_exactly_one_time_selector() {
    // The CLI validates the documented surface before any IPC request, so a
    // disposable home and no daemon are enough.
    let home = scratch::dir(format!("pq-cli-history-{}", Uuid::new_v4()));
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(args)
            .env("POSTQUAY_HOME", &home)
            .output()
            .expect("run postquay")
    };

    let output = run(&[
        "history",
        "preview",
        "--channel",
        "pilot",
        "--scope",
        "local",
        "--older-than",
        "90d",
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("json_required")
    );

    for args in [
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "local",
            "--json",
        ][..],
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "local",
            "--before",
            "2026-01-01T00:00:00Z",
            "--older-than",
            "90d",
            "--json",
        ][..],
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "everywhere",
            "--older-than",
            "90d",
            "--json",
        ][..],
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "server",
            "--older-than",
            "90d",
            "--attachments-only",
            "--profile",
            "work",
            "--json",
        ][..],
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "server",
            "--older-than",
            "90d",
            "--json",
        ][..],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("invalid_request"),
            "{args:?}"
        );
    }

    let output = run(&[
        "history",
        "preview",
        "--channel",
        "pilot",
        "--scope",
        "local",
        "--older-than",
        "90d",
        "--json",
    ]);
    // A valid spelling reaches IPC; without a daemon the service is
    // unavailable rather than an argument error.
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("service_unavailable")
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn history_apply_and_retrieve_validate_their_exact_spellings() {
    let home = scratch::dir(format!("pq-cli-history-{}", Uuid::new_v4()));
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(args)
            .env("POSTQUAY_HOME", &home)
            .output()
            .expect("run postquay")
    };
    let thread = Uuid::new_v4().to_string();
    let preview = Uuid::new_v4().to_string();

    for (expected, args) in [
        (
            "json_required",
            &["history", "apply", "--preview", preview.as_str()][..],
        ),
        ("invalid_request", &["history", "apply", "--json"][..]),
        (
            "invalid_request",
            &["history", "apply", "--preview", "not-a-uuid", "--json"][..],
        ),
        (
            "unsupported_command",
            &[
                "history",
                "apply",
                "--preview",
                preview.as_str(),
                "--yes",
                "--json",
            ][..],
        ),
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(envelope(&output)["error"]["code"], expected, "{args:?}");
    }

    for (expected, args) in [
        (
            "json_required",
            &[
                "history",
                "retrieve",
                "--channel",
                "pilot",
                "--thread",
                thread.as_str(),
            ][..],
        ),
        (
            "unsupported_command",
            &[
                "history",
                "retrieve",
                "--channel",
                "pilot",
                "--thread",
                thread.as_str(),
                "--json",
                "--before",
                "2026-01-01T00:00:00Z",
            ][..],
        ),
        (
            "invalid_request",
            &["history", "retrieve", "--channel", "pilot", "--json"][..],
        ),
        (
            "invalid_request",
            &[
                "history",
                "retrieve",
                "--channel",
                "pilot",
                "--thread",
                "not-a-uuid",
                "--json",
            ][..],
        ),
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(envelope(&output)["error"]["code"], expected, "{args:?}");
    }

    // Valid spellings reach IPC; without a daemon the service is unavailable.
    for args in [
        &["history", "apply", "--preview", preview.as_str(), "--json"][..],
        &[
            "history",
            "retrieve",
            "--channel",
            "pilot",
            "--thread",
            thread.as_str(),
            "--json",
        ][..],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(4), "{args:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("service_unavailable"),
            "{args:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn inbox_and_wait_options_are_bounded_before_dispatch() {
    for args in [
        &["agent", "inbox", "--limit", "0", "--json"][..],
        &["agent", "inbox", "--limit", "101", "--json"][..],
        &["agent", "inbox", "--limit", "not-a-number", "--json"][..],
        &["agent", "wait", "--timeout", "0", "--json"][..],
        &["agent", "wait", "--timeout", "301", "--json"][..],
        &["agent", "wait", "--timeout", "not-a-number", "--json"][..],
        &["agent", "wait", "--after-seq", "-1", "--json"][..],
        &["agent", "wait", "--after-seq", "not-a-number", "--json"][..],
    ] {
        let output = postquay(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("invalid_payload"),
            "{args:?}"
        );
    }

    // Unknown option spellings are a usage refusal that names the shipped
    // surface rather than a retryable service error.
    for args in [
        &["agent", "inbox", "--bogus", "--json"][..],
        &["agent", "wait", "--bogus", "--json"][..],
    ] {
        let output = postquay(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let value = envelope(&output);
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("unsupported_command"),
            "{args:?}"
        );
        assert!(
            value["error"]["description"]
                .as_str()
                .unwrap_or_default()
                .contains("postquay agent context --json"),
            "{args:?}"
        );
    }

    // Valid bounds reach IPC; without a session the answer is session_required.
    for args in [
        &["agent", "inbox", "--open", "--limit", "100", "--json"][..],
        &[
            "agent",
            "wait",
            "--timeout",
            "300",
            "--after-seq",
            "0",
            "--json",
        ][..],
    ] {
        let output = postquay(args);
        assert_eq!(output.status.code(), Some(5), "{args:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("session_required"),
            "{args:?}"
        );
    }
}

#[test]
fn stdin_is_read_only_with_an_explicit_stdin_flag() {
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take()
                && child.try_wait().ok().flatten().is_none()
            {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    // claim/renew/release take an optional body. Without --stdin the process
    // must answer without reading the open pipe.
    for operation in ["claim", "renew", "release"] {
        let id = Uuid::new_v4().to_string();
        let home = scratch::dir(format!("pq-cli-{}", Uuid::new_v4()));
        let mut guard = ChildGuard(Some(
            Command::new(env!("CARGO_BIN_EXE_postquay"))
                .args(["agent", operation, &id, "--json"])
                .env("POSTQUAY_HOME", &home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn the postquay binary"),
        ));
        let child = guard.0.as_mut().expect("child");
        // Keep the write end open: a CLI that reads stdin would block here.
        let _stdin = child.stdin.take().expect("stdin");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                assert_eq!(status.code(), Some(5), "{operation}");
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{operation} read stdin without --stdin");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[test]
fn per_command_unknown_stdin_fields_are_named_before_dispatch() {
    let message_id = Uuid::new_v4().to_string();
    let cases: [(&[&str], &[u8]); 4] = [
        (
            &["agent", "send", "--stdin", "--json"],
            br#"{"to":"owner","body":"hello","bogus":"x"}"#,
        ),
        (
            &["agent", "reply", "--stdin", "--json"],
            br#"{"parent_id":"00000000-0000-4000-8000-000000000001","body":"hello","to":"owner"}"#,
        ),
        (
            &["agent", "claim", message_id.as_str(), "--stdin", "--json"],
            br#"{"fence":"1"}"#,
        ),
        (
            &["agent", "release", message_id.as_str(), "--stdin", "--json"],
            br#"{"fencing":"1"}"#,
        ),
    ];
    for (args, stdin) in cases {
        let output = postquay_stdin(args, stdin);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let value = envelope(&output);
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("invalid_request"),
            "{args:?}"
        );
        assert!(
            value["error"]["description"]
                .as_str()
                .unwrap_or_default()
                .contains("payload field"),
            "{args:?}"
        );
    }
}

#[test]
fn oversized_stdin_is_refused_before_any_daemon_call() {
    let payload = format!(
        "{{\"to\":\"owner\",\"body\":\"{}\"}}",
        "x".repeat(129 * 1024)
    );
    let output = postquay_stdin(&["agent", "send", "--stdin", "--json"], payload.as_bytes());
    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("input_too_large"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
}

#[test]
fn help_lists_the_project_local_skills_surface() {
    let output = postquay(&["--help"]);
    assert_eq!(output.status.code(), Some(0));
    let help = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert!(help.contains("postquay skills plan [--host HOST|all] [--project PATH] --json"));
    assert!(
        help.contains(
            "postquay skills install [--host HOST|all] [--project PATH] [--force] --json"
        )
    );
    assert!(
        help.contains("postquay skills update [--host HOST|all] [--project PATH] [--force] --json")
    );
    assert!(help.contains("postquay skills uninstall [--host HOST|all] [--project PATH] --json"));
    assert!(help.contains("skill_conflict"));
    assert!(help.contains("host_required"));
    assert!(help.contains("codex, antigravity, opencode,"));
    assert!(output.stderr.is_empty());
}

#[test]
fn skills_commands_require_json_and_refuse_bad_argument_shapes() {
    let project = tempfile::TempDir::new().expect("temp project");
    let dir = project.path();

    let output = postquay_in(dir, &["skills"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("missing_command")
    );

    let output = postquay_in(dir, &["skills", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unsupported_command")
    );

    for args in [
        vec!["skills", "plan", "--host", "all"],
        vec!["skills", "install", "--host", "codex"],
        vec!["skills", "update", "--host", "codex"],
        vec!["skills", "uninstall", "--host", "codex"],
    ] {
        let output = postquay_in(dir, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("json_required"),
            "{args:?}"
        );
    }

    for args in [
        vec![
            "skills", "install", "--host", "codex", "--host", "omp", "--json",
        ],
        vec!["skills", "plan", "--host", "all", "--json", "--json"],
        vec![
            "skills",
            "uninstall",
            "--host",
            "codex",
            "--force",
            "--json",
        ],
        vec!["skills", "plan", "--host", "all", "--bogus", "--json"],
        vec!["skills", "install", "extra", "--json"],
    ] {
        let output = postquay_in(dir, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("unsupported_command"),
            "{args:?}"
        );
    }

    for args in [
        vec!["skills", "plan", "--host"],
        vec!["skills", "plan", "--project"],
        vec!["skills", "install", "--host", "codex", "--project"],
    ] {
        let output = postquay_in(dir, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("invalid_request"),
            "{args:?}"
        );
    }
}

#[test]
fn skills_exit_codes_match_the_documented_mapping() {
    let project = tempfile::TempDir::new().expect("temp project");
    let dir = project.path();

    let output = postquay_in(dir, &["skills", "install", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("host_required")
    );

    let output = postquay_in(dir, &["skills", "plan", "--host", "cursor", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("unsupported_host")
    );

    let missing = dir.join("missing");
    let output = postquay_in(
        dir,
        &[
            "skills",
            "plan",
            "--project",
            missing.to_str().expect("utf-8 path"),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_project")
    );

    let output = postquay_in(dir, &["skills", "install", "--host", "codex", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let edited = dir.join(".agents/skills/postquay/SKILL.md");
    std::fs::write(&edited, "user edit\n").expect("edit");
    let output = postquay_in(dir, &["skills", "update", "--host", "codex", "--json"]);
    assert_eq!(output.status.code(), Some(6));
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("skill_conflict"));
    assert_eq!(
        value["error"]["details"]["paths"],
        serde_json::json!([".agents/skills/postquay/SKILL.md"])
    );

    std::fs::remove_file(dir.join(".postquay/skills.json")).expect("remove manifest");
    let output = postquay_in(dir, &["skills", "update", "--host", "codex", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("skill_unmanaged")
    );
}

#[test]
fn help_lists_the_read_only_legacy_inventory_surface() {
    let output = postquay(&["--help"]);
    assert_eq!(output.status.code(), Some(0));
    let help = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert!(help.contains("postquay legacy inventory --share PATH [--channel-id UUID] --json"));
    assert!(help.contains("postquay legacy attach --share PATH --role OWNER|INFRA --channel NAME"));
    assert!(help.contains("postquay legacy detach --channel NAME --json"));
    assert!(help.contains("postquay legacy status [--channel NAME] --json"));
    assert!(help.contains("postquay legacy import --share PATH --channel NAME"));
    assert!(help.contains("postquay legacy cutover plan --channel NAME --json"));
    assert!(help.contains("postquay legacy cutover freeze --channel NAME --json"));
    assert!(help.contains("postquay legacy cutover import-delta --channel NAME --json"));
    assert!(help.contains("postquay legacy cutover parity --channel NAME --json"));
    assert!(help.contains("postquay legacy cutover activate --channel NAME"));
    assert!(help.contains("[--accept-unresolved COUNT] --json"));
    assert!(help.contains("unresolved_replies"));
    assert!(
        help.contains("postquay legacy cutover rollback-export --channel NAME --out DIR --json")
    );
    assert!(help.contains("postquay legacy cutover status --channel NAME --json"));
    assert!(help.contains("legacy_parity_failed"));
    assert!(help.contains("legacy_export_failed"));
    assert!(help.contains("legacy_manifest_mismatch"));
    assert!(help.contains("legacy_share_unavailable"));
    assert!(help.contains("legacy_channel_invalid"));
    assert!(help.contains("legacy_channel_mismatch"));
    assert!(help.contains("unsupported_legacy"));
}

#[test]
fn legacy_inventory_requires_json_and_refuses_bad_argument_shapes() {
    let dir = scratch::dir(format!("pq-cli-legacy-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let share = dir.join("share");
    std::fs::create_dir_all(&share).expect("share");

    for (values, code) in [
        (
            &["legacy", "inventory", "--share", "share"][..],
            "json_required",
        ),
        (&["legacy", "inventory", "--json"][..], "invalid_request"),
        (&["legacy", "inventory", "--share"][..], "invalid_request"),
        (
            &["legacy", "inventory", "--channel-id"][..],
            "invalid_request",
        ),
        (
            &[
                "legacy",
                "inventory",
                "--share",
                "a",
                "--share",
                "b",
                "--json",
            ][..],
            "unsupported_command",
        ),
        (
            &["legacy", "inventory", "--share", "a", "--json", "--json"][..],
            "unsupported_command",
        ),
        (
            &["legacy", "inventory", "--share", "a", "--bogus", "--json"][..],
            "unsupported_command",
        ),
        (
            &["legacy", "inventory", "--share", "a", "extra", "--json"][..],
            "unsupported_command",
        ),
        (
            &[
                "legacy",
                "inventory",
                "--share",
                "a",
                "--channel-id",
                "not-a-uuid",
                "--json",
            ][..],
            "invalid_request",
        ),
        (
            &["legacy", "status", "--share", "a", "--json"][..],
            "unsupported_command",
        ),
        (&["legacy"][..], "missing_command"),
    ] {
        let output = postquay_in(&dir, values);
        assert_eq!(output.status.code(), Some(2), "{values:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some(code),
            "{values:?}"
        );
    }

    let output = postquay_in(
        &dir,
        &["legacy", "inventory", "--share", "absent", "--json"],
    );
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("legacy_share_unavailable")
    );
}

#[test]
fn legacy_attach_detach_status_require_json_and_their_fields() {
    let dir = scratch::dir(format!("pq-cli-legacy-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");

    for (values, code) in [
        (
            &[
                "legacy",
                "attach",
                "--share",
                "a",
                "--role",
                "OWNER",
                "--channel",
                "cleanroom",
                "--map",
                "OWNER=owner,INFRA=infra",
            ][..],
            "json_required",
        ),
        (
            &[
                "legacy",
                "attach",
                "--share",
                "a",
                "--role",
                "OWNER",
                "--channel",
                "cleanroom",
                "--json",
            ][..],
            "invalid_request",
        ),
        (
            &[
                "legacy",
                "attach",
                "--share",
                "a",
                "--role",
                "BAD",
                "--channel",
                "cleanroom",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--json",
            ][..],
            "legacy_channel_invalid",
        ),
        (&["legacy", "detach", "--json"][..], "invalid_request"),
        (
            &[
                "legacy",
                "detach",
                "--share",
                "a",
                "--channel",
                "c",
                "--json",
            ][..],
            "unsupported_command",
        ),
        (
            &["legacy", "status", "--share", "a", "--json"][..],
            "unsupported_command",
        ),
    ] {
        let output = postquay_in(&dir, values);
        assert_eq!(output.status.code(), Some(2), "{values:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some(code),
            "{values:?}"
        );
    }

    // A valid status without a running service is the documented exit 4.
    let output = postquay_in(&dir, &["legacy", "status", "--json"]);
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("service_unavailable")
    );
}

#[test]
fn legacy_import_requires_json_and_its_fields() {
    let dir = scratch::dir(format!("pq-cli-legacy-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");

    for (values, code) in [
        (
            &[
                "legacy",
                "import",
                "--share",
                "a",
                "--channel",
                "migration",
                "--map",
                "OWNER=owner,INFRA=infra",
            ][..],
            "json_required",
        ),
        (
            &[
                "legacy",
                "import",
                "--channel",
                "migration",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--json",
            ][..],
            "invalid_request",
        ),
        (
            &[
                "legacy",
                "import",
                "--share",
                "a",
                "--channel",
                "migration",
                "--json",
            ][..],
            "invalid_request",
        ),
        (
            &[
                "legacy",
                "import",
                "--share",
                "a",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--json",
            ][..],
            "invalid_request",
        ),
        (
            &[
                "legacy",
                "import",
                "--share",
                "a",
                "--role",
                "OWNER",
                "--channel",
                "migration",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--json",
            ][..],
            "unsupported_command",
        ),
        (
            &[
                "legacy",
                "import",
                "--share",
                "a",
                "--channel",
                "migration",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--dry-run",
                "--dry-run",
                "--json",
            ][..],
            "unsupported_command",
        ),
        (
            &[
                "legacy",
                "import",
                "--share",
                "a",
                "--channel",
                "migration",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--bogus",
                "--json",
            ][..],
            "unsupported_command",
        ),
    ] {
        let output = postquay_in(&dir, values);
        assert_eq!(output.status.code(), Some(2), "{values:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some(code),
            "{values:?}"
        );
    }

    // A valid import without a running service is the documented exit 4; the
    // daemon performs the preflight and the role-map check.
    let output = postquay_in(
        &dir,
        &[
            "legacy",
            "import",
            "--share",
            "a",
            "--channel",
            "migration",
            "--map",
            "OWNER=owner,INFRA=infra",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("service_unavailable")
    );
}

#[test]
fn doctor_spellings_and_exit_codes_match_the_documented_surface() {
    // A fresh disposable home with no state directory is a valid fresh install.
    let home = scratch::dir(format!("pq-cli-doctor-{}", Uuid::new_v4()));
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["doctor", "--json"])
        .env("POSTQUAY_HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run postquay");
    assert_eq!(output.status.code(), Some(0));
    let value = envelope(&output);
    assert_eq!(value["data"]["status"].as_str(), Some("ok"));
    assert_eq!(value["data"]["schema_version"].as_i64(), None);
    assert!(!home.exists(), "doctor must not create the state directory");

    let human = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["doctor"])
        .env("POSTQUAY_HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run postquay");
    assert_eq!(human.status.code(), Some(0));
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("binary: ok"));
    assert!(text.contains("status: ok"));

    for (values, code) in [
        (&["doctor", "--bogus"][..], "unsupported_command"),
        (&["doctor", "--json", "--json"][..], "invalid_request"),
        (&["doctor", "--bundle"][..], "invalid_request"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(values)
            .env("POSTQUAY_HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run postquay");
        assert_eq!(output.status.code(), Some(2), "{values:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some(code),
            "{values:?}"
        );
    }

    let help = postquay(&["--help"]);
    assert!(help.status.success());
    assert!(
        String::from_utf8_lossy(&help.stdout)
            .contains("postquay doctor [--json] [--bundle PATH] [--require-service]")
    );
}

#[test]
fn version_prints_the_compiled_binary_version() {
    let output = postquay(&["--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        format!("postquay {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(output.stderr.is_empty());

    let output = postquay(&["--version", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let value = envelope(&output);
    assert_eq!(value["version"].as_str(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(value["managed"].as_bool(), Some(false));
    assert!(value["release_version"].is_null());
    assert_eq!(value["target"].as_str(), Some(env!("POSTQUAY_TARGET")));
    assert!(output.stderr.is_empty());
}

#[test]
fn self_verify_requires_arguments_and_reports_missing_files() {
    let missing = postquay(&["self"]);
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(
        envelope(&missing)["error"]["code"].as_str(),
        Some("missing_command")
    );

    let missing_arguments = postquay(&["self", "verify"]);
    assert_eq!(missing_arguments.status.code(), Some(2));
    assert_eq!(
        envelope(&missing_arguments)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let duplicate = postquay(&["self", "verify", "--manifest", "a", "--manifest", "b"]);
    assert_eq!(duplicate.status.code(), Some(2));
    assert_eq!(
        envelope(&duplicate)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let no_trust = postquay(&[
        "self",
        "verify",
        "--manifest",
        "a",
        "--signature",
        "b",
        "--archive",
        "c",
    ]);
    assert_eq!(no_trust.status.code(), Some(2));
    assert_eq!(
        envelope(&no_trust)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let two_trusts = postquay(&[
        "self",
        "verify",
        "--manifest",
        "a",
        "--signature",
        "b",
        "--archive",
        "c",
        "--trust-key",
        "d",
        "--trust-store",
        "e",
    ]);
    assert_eq!(two_trusts.status.code(), Some(2));
    assert_eq!(
        envelope(&two_trusts)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let missing_files = postquay(&[
        "self",
        "verify",
        "--manifest",
        "/nonexistent/postquay-manifest.json",
        "--signature",
        "/nonexistent/postquay-manifest.json.sig",
        "--archive",
        "/nonexistent/postquay.tar.gz",
        "--trust-key",
        "/nonexistent/postquay-key.pub",
        "--json",
    ]);
    assert_eq!(missing_files.status.code(), Some(3));
    assert_eq!(
        envelope(&missing_files)["error"]["code"].as_str(),
        Some("not_found")
    );

    let unknown = postquay(&["self", "verify", "--bogus"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(
        envelope(&unknown)["error"]["code"].as_str(),
        Some("unsupported_command")
    );
}

#[test]
fn self_snapshot_and_uninstall_fail_closed_without_install() {
    let snapshot = postquay(&["self", "snapshot", "--json"]);
    assert_eq!(snapshot.status.code(), Some(3));
    assert_eq!(
        envelope(&snapshot)["error"]["code"].as_str(),
        Some("not_found")
    );

    let uninstall = postquay(&["uninstall", "--json"]);
    assert_eq!(uninstall.status.code(), Some(6));
    assert_eq!(
        envelope(&uninstall)["error"]["code"].as_str(),
        Some("uninstall_conflict")
    );

    let purge = postquay(&["uninstall", "--purge-data", "--json"]);
    assert_eq!(purge.status.code(), Some(6));
    assert_eq!(
        envelope(&purge)["error"]["code"].as_str(),
        Some("uninstall_conflict")
    );

    let unknown = postquay(&["uninstall", "--bogus"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(
        envelope(&unknown)["error"]["code"].as_str(),
        Some("unsupported_command")
    );

    let snapshot_unknown = postquay(&["self", "snapshot", "--bogus"]);
    assert_eq!(snapshot_unknown.status.code(), Some(2));
    assert_eq!(
        envelope(&snapshot_unknown)["error"]["code"].as_str(),
        Some("unsupported_command")
    );
}

#[test]
fn self_update_and_rollback_route_spellings_and_fail_closed_without_an_install() {
    let check = postquay(&["self", "update", "--check", "--json"]);
    assert_eq!(check.status.code(), Some(2));
    assert_eq!(
        envelope(&check)["error"]["code"].as_str(),
        Some("invalid_request"),
        "a source build must not claim a managed install"
    );

    let update = postquay(&["self", "update", "--json"]);
    assert_eq!(update.status.code(), Some(2));
    assert_eq!(
        envelope(&update)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let rollback = postquay(&["self", "rollback", "--yes", "--json"]);
    assert_eq!(rollback.status.code(), Some(2));
    assert_eq!(
        envelope(&rollback)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    // --check never mutates, so it refuses --yes and --allow-downgrade.
    let check_yes = postquay(&["self", "update", "--check", "--yes"]);
    assert_eq!(check_yes.status.code(), Some(2));
    assert_eq!(
        envelope(&check_yes)["error"]["code"].as_str(),
        Some("invalid_request")
    );
    let check_downgrade = postquay(&["self", "update", "--check", "--allow-downgrade"]);
    assert_eq!(check_downgrade.status.code(), Some(2));
    assert_eq!(
        envelope(&check_downgrade)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let duplicate_version =
        postquay(&["self", "update", "--version", "0.1.0", "--version", "0.1.1"]);
    assert_eq!(duplicate_version.status.code(), Some(2));
    assert_eq!(
        envelope(&duplicate_version)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let unknown_update = postquay(&["self", "update", "--bogus"]);
    assert_eq!(unknown_update.status.code(), Some(2));
    assert_eq!(
        envelope(&unknown_update)["error"]["code"].as_str(),
        Some("unsupported_command")
    );

    let unknown_rollback = postquay(&["self", "rollback", "--bogus"]);
    assert_eq!(unknown_rollback.status.code(), Some(2));
    assert_eq!(
        envelope(&unknown_rollback)["error"]["code"].as_str(),
        Some("unsupported_command")
    );

    let duplicate_yes = postquay(&["self", "rollback", "--yes", "--yes"]);
    assert_eq!(duplicate_yes.status.code(), Some(2));
    assert_eq!(
        envelope(&duplicate_yes)["error"]["code"].as_str(),
        Some("invalid_request")
    );
}

/// A program that asked for JSON gets an answer, not a question, even when it
/// runs in a terminal.
#[cfg(unix)]
#[test]
fn json_output_never_waits_for_somebody_at_a_terminal() {
    let home = tempfile::tempdir().expect("home");
    for (line, code) in [
        ("channel join --profile ops --json", "invitation_required"),
        (
            "channel account-leave --profile ops --channel c --json",
            "confirmation_required",
        ),
        (
            "channel detach --profile ops --channel c --json",
            "confirmation_required",
        ),
        (
            "channel reattach --profile ops --channel c --json",
            "confirmation_required",
        ),
        (
            "channel archive --profile ops --channel c --ticket t --json",
            "confirmation_required",
        ),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
        command
            .args(line.split(' '))
            .env("POSTQUAY_HOME", home.path().join("state"));
        let output = terminal::at_a_terminal(&mut command);
        assert_eq!(output.status.code(), Some(2), "{line}: {output:?}");
        let answer: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("one JSON answer");
        assert_eq!(answer["error"]["code"], code, "{line}");
        if line.starts_with("channel archive") {
            let desc = answer["error"]["description"]
                .as_str()
                .expect("description");
            assert!(
                desc.contains("--confirm"),
                "channel archive confirmation_required must name --confirm: {desc}"
            );
            assert!(
                !desc.contains("--yes"),
                "channel archive confirmation_required must not suggest --yes: {desc}"
            );
        }
    }
}

/// A file name of another system may not be text. That is refused, not a crash.
#[cfg(target_os = "linux")]
#[test]
fn an_argument_that_is_not_text_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["thread".as_ref(), std::ffi::OsStr::from_bytes(b"\xff\xfe")])
        .output()
        .expect("run");
    let told = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(told.contains("invalid_request"), "{output:?}");
}

/// `head` closes the pipe once it has read enough. That is no fault of ours.
#[test]
fn a_reader_that_leaves_early_is_no_crash() {
    for (args, code) in [(&["--help"][..], 0), (&["unknown-verb"], 2)] {
        let (reader, writer) = std::io::pipe().expect("pipe");
        drop(reader);
        let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(writer.try_clone().expect("the same pipe"))
            .stderr(writer)
            .status()
            .expect("run");
        assert_eq!(output.code(), Some(code), "{args:?}");
    }
}
