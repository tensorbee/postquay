//! F-044 command-surface and eligibility checks that do not need a daemon.
//!
//! Argument validation happens in the CLI before any IPC request, so these
//! tests use only the real binary and a disposable `POSTQUAY_HOME`. The engine
//! itself is covered by the in-module unit tests; the server route is covered
//! by `tests/server_retention.rs`.

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use uuid::Uuid;

fn home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    scratch::dir(format!("pq-retention-{}-{}", std::process::id(), &id[..8]))
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        .output()
        .expect("run postquay")
}

fn envelope(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid envelope: {error}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn code(output: &Output) -> String {
    envelope(output)["error"]["code"]
        .as_str()
        .expect("error code")
        .to_owned()
}

#[test]
fn history_preview_rejects_ambiguous_and_invalid_time_selectors() {
    let home = home();

    let output = run(
        &home,
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "local",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(code(&output), "invalid_request");

    let output = run(
        &home,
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
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(code(&output), "invalid_request");

    let output = run(
        &home,
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "everywhere",
            "--before",
            "2026-01-01T00:00:00Z",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(code(&output), "invalid_request");

    let output = run(
        &home,
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "local",
            "--older-than",
            "0d",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(code(&output), "invalid_request");

    let output = run(
        &home,
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "server",
            "--attachments-only",
            "--older-than",
            "90d",
            "--profile",
            "work",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(code(&output), "invalid_request");

    let output = run(
        &home,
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
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(code(&output), "invalid_request");
}

#[test]
fn a_valid_local_preview_reaches_the_service_budget() {
    let home = home();
    // No daemon is running, so the request fails before any preview is made.
    // The point is that the CLI accepted the documented spelling and reached
    // IPC rather than refusing the arguments.
    let output = run(
        &home,
        &[
            "history",
            "preview",
            "--channel",
            "pilot",
            "--scope",
            "local",
            "--older-than",
            "90d",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(code(&output), "service_unavailable");
}

#[test]
fn help_documents_the_history_preview_surface() {
    let home = home();
    let output = run(&home, &["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("postquay history preview --channel NAME_OR_ID"));
    assert!(help.contains("--scope local|server"));
    assert!(help.contains("--older-than AGE"));
    assert!(help.contains("TRIM NAME ID8 COUNT"));
}
