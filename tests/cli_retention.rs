//! F-048 `history policy` command surface. Synthetic temporary homes only; no
//! service, profile, identity provider or server is contacted.

use serde_json::Value;
use std::process::{Command, Output, Stdio};
use uuid::Uuid;

fn postquay(args: &[&str]) -> Output {
    let home = std::env::temp_dir().join(format!("pq-cli-retention-{}", Uuid::new_v4()));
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

#[test]
fn help_lists_the_policy_commands_and_their_flags() {
    let output = postquay(&["--help"]);
    assert_eq!(output.status.code(), Some(0));
    let help = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert!(help.contains("postquay history policy --channel NAME_OR_ID"));
    assert!(help.contains("postquay history policy status --channel NAME_OR_ID"));
    assert!(help.contains("--scope local|server"));
    assert!(help.contains("--enable|--update|--disable"));
    assert!(help.contains("--interval daily|weekly|off"));
    assert!(help.contains("--max-batch N"));
    assert!(help.contains("--expires-in DAYS"));
    assert!(help.contains("--confirm PHRASE"));
}

#[test]
fn the_policy_route_requires_json_scope_and_a_server_profile_before_any_service_call() {
    let output = postquay(&[
        "history",
        "policy",
        "--channel",
        "pilot",
        "--scope",
        "local",
        "--enable",
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("json_required")
    );

    let output = postquay(&[
        "history",
        "policy",
        "--channel",
        "pilot",
        "--scope",
        "elsewhere",
        "--enable",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let output = postquay(&[
        "history",
        "policy",
        "--channel",
        "pilot",
        "--scope",
        "server",
        "--enable",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let output = postquay(&[
        "history",
        "policy",
        "--channel",
        "pilot",
        "--scope",
        "local",
        "--enable",
        "--disable",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let output = postquay(&[
        "history",
        "policy",
        "--channel",
        "pilot",
        "--scope",
        "local",
        "--enable",
        "--older-than",
        "not-an-age",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_request")
    );

    let output = postquay(&[
        "history",
        "policy",
        "--channel",
        "pilot",
        "--scope",
        "local",
        "--enable",
        "--interval",
        "monthly",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("invalid_request")
    );
}

#[test]
fn a_policy_command_without_a_service_is_reported_without_any_content() {
    let output = postquay(&[
        "history",
        "policy",
        "status",
        "--channel",
        "pilot",
        "--json",
    ]);
    assert!(!output.status.success());
    let body = envelope(&output);
    assert_eq!(
        body["error"]["code"].as_str(),
        Some("service_unavailable"),
        "{body}"
    );
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(!text.contains("synthetic body"), "{text}");
    assert!(!text.contains("subject"), "{text}");
}
