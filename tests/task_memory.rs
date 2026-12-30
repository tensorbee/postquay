//! F-070 through the normal CLI, disposable daemon and approved bindings.
#![cfg(unix)]

#[path = "support/agent.rs"]
mod agent;

use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

fn ok(output: std::process::Output) -> Value {
    let result = agent::envelope(&output);
    assert!(output.status.success(), "{result}");
    result["data"].clone()
}

fn error(output: std::process::Output, code: &str) {
    assert!(!output.status.success());
    let result = agent::envelope(&output);
    assert_eq!(result["error"]["code"], code, "{result}");
}

fn project(home: &Path, name: &str) -> (std::path::PathBuf, String) {
    ok(agent::run(
        home,
        &["channel", "create", name, "--agent", "builder"],
    ));
    let root = home.join(name);
    std::fs::create_dir(&root).expect("worktree");
    let binding = agent::bind(home, &root, name, "builder");
    ok(agent::run(home, &["channel", "start", name]));
    (root, binding)
}

#[test]
fn task_memory_survives_migration_and_kill_and_stays_in_its_project() {
    let home = agent::home();
    let mut daemon = agent::start(&home);
    agent::wait_ready(&home);
    let (root, binding) = project(&home, "original");
    let (other, other_binding) = project(&home, "unrelated");

    daemon.kill().expect("stop for the previous-schema fixture");
    daemon.wait().expect("reap daemon");
    let db = rusqlite::Connection::open(home.join("journal.sqlite")).expect("journal");
    db.busy_timeout(std::time::Duration::from_secs(5))
        .expect("busy timeout");
    db.execute_batch("DROP TABLE task_events; DROP TABLE tasks; PRAGMA user_version = 22;")
        .expect("fixture retains the schema 22 project data");
    daemon = agent::start(&home);
    agent::wait_ready(&home);
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("version");
    assert_eq!(version, 23);

    let create = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "title": "Synthetic task",
        "goal": "Record the next validation step",
    });
    let create_task = || {
        agent::session_run_stdin(
            &home,
            &root,
            &binding,
            &["agent", "memory", "create", "--stdin", "--json"],
            create.to_string().as_bytes(),
        )
    };

    db.execute_batch(
        "CREATE TRIGGER refuse_task_event BEFORE INSERT ON task_events
         BEGIN SELECT RAISE(ABORT, 'injected journal failure'); END;",
    )
    .expect("fail the transaction after creating the task row");
    error(create_task(), "journal_error");
    for table in ["tasks", "task_events"] {
        let count: i64 = db
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(count, 0, "partial write in {table}");
    }
    db.execute_batch("DROP TRIGGER refuse_task_event")
        .expect("allow the retry");
    let receipt = ok(create_task());
    assert_eq!(
        ok(create_task()),
        receipt,
        "a replay returns the original receipt"
    );

    let mut different = create.clone();
    different["goal"] = json!("different");
    error(
        agent::session_run_stdin(
            &home,
            &root,
            &binding,
            &["agent", "memory", "create", "--stdin", "--json"],
            different.to_string().as_bytes(),
        ),
        "operation_conflict",
    );

    let task = receipt["task_id"].as_str().expect("task ID");
    let append = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "task_id": task,
        "kind": "decision",
        "text": "Run the focused check next",
    });
    let append_at = |cwd: &Path, binding: &str, input: &Value| {
        agent::session_run_stdin(
            &home,
            cwd,
            binding,
            &["agent", "memory", "append", "--stdin", "--json"],
            input.to_string().as_bytes(),
        )
    };
    let append_receipt = ok(append_at(&root, &binding, &append));
    error(append_at(&other, &other_binding, &append), "not_found");
    let resume = ["agent", "memory", "resume", "--task", task, "--json"];
    error(
        agent::session_run_in(&home, &other, &other_binding, &resume),
        "not_found",
    );
    error(agent::run(&home, &resume), "session_required");

    daemon
        .kill()
        .expect("abrupt daemon stop after acknowledgement");
    daemon.wait().expect("reap daemon");
    let _daemon = agent::start(&home);
    agent::wait_ready(&home);
    assert_eq!(ok(append_at(&root, &binding, &append)), append_receipt);
    let recovered = ok(agent::session_run_in(&home, &root, &binding, &resume));
    assert_eq!(recovered["brief"]["title"], "Synthetic task");
    assert_eq!(recovered["sync_state"], "local_only");
    assert_eq!(recovered["events"].as_array().expect("events").len(), 2);
    assert_eq!(recovered["events"][0]["text"], "Run the focused check next");
    assert_eq!(recovered["events"][0]["author"]["binding_id"], binding);

    let mut oversized = append.clone();
    oversized["operation_id"] = json!(Uuid::new_v4().to_string());
    oversized["text"] = json!("é".repeat(4097));
    error(append_at(&root, &binding, &oversized), "invalid_payload");
    for number in 0..16 {
        let update = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "task_id": task,
            "kind": "progress",
            "text": format!("Synthetic progress {number}"),
        });
        ok(append_at(&root, &binding, &update));
    }
    let latest = ok(agent::session_run_in(&home, &root, &binding, &resume));
    assert_eq!(latest["events"].as_array().expect("first page").len(), 16);
    let before = latest["next_before"].as_i64().expect("cursor").to_string();
    let earlier = ok(agent::session_run_in(
        &home,
        &root,
        &binding,
        &[
            "agent", "memory", "resume", "--task", task, "--before", &before, "--json",
        ],
    ));
    assert_eq!(earlier["events"].as_array().expect("second page").len(), 2);
    assert!(earlier["next_before"].is_null());
}
