use serde_json::Value;
use std::process::{Command, Output, Stdio};
use uuid::Uuid;

fn postquay(args: &[&str]) -> Output {
    let home = std::env::temp_dir().join(format!("pq-cli-{}", Uuid::new_v4()));
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run the postquay binary")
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
    assert!(help.contains("postquay agent <command> --json"));
    assert!(help.contains("context"));
    assert!(help.contains("wait"));
    assert!(!help.contains("postquay [tui]"));
    assert!(output.stderr.is_empty());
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
fn agent_operations_require_json_and_a_running_service() {
    let missing_json = postquay(&["agent", "context"]);

    assert_eq!(missing_json.status.code(), Some(2));
    let value = envelope(&missing_json);
    assert_eq!(value["error"]["code"].as_str(), Some("json_required"));
    assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
    assert_uuid(&value);

    let context = postquay(&["agent", "context", "--json"]);
    #[cfg(unix)]
    {
        assert_eq!(context.status.code(), Some(4));
        let value = envelope(&context);
        assert_eq!(value["error"]["code"].as_str(), Some("service_unavailable"));
        assert_eq!(value["error"]["retryable"].as_bool(), Some(true));
        assert_uuid(&value);
    }
    #[cfg(not(unix))]
    {
        assert_eq!(context.status.code(), Some(2));
        let value = envelope(&context);
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("unsupported_platform")
        );
        assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
        assert_uuid(&value);
    }

    for operation in ["inbox", "send", "wait"] {
        let output = postquay(&["agent", operation, "--json"]);

        assert_eq!(output.status.code(), Some(4), "{operation}");
        let value = envelope(&output);
        assert_eq!(value["version"].as_u64(), Some(1));
        assert_eq!(value["ok"].as_bool(), Some(false));
        assert_eq!(
            value["error"]["code"].as_str(),
            Some("service_unavailable"),
            "{operation}"
        );
        assert_eq!(value["error"]["retryable"].as_bool(), Some(true));
        assert_uuid(&value);
    }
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
            "json_required",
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
fn production_tui_is_not_implicitly_available() {
    let output = postquay(&["tui"]);

    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("unsupported_command"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SANDBOX"));
}

#[test]
fn demo_requires_an_interactive_terminal_and_opens_no_sample_data() {
    let output = postquay(&["demo"]);

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("interactive terminal"));
    assert!(output.stdout.is_empty());
}
