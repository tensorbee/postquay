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
    db.execute_batch("DROP TABLE personal_preferences; DROP TABLE removed_task_operations; DROP TABLE task_removals; DROP TABLE task_brief_edits; DROP TABLE task_events; DROP TABLE tasks; PRAGMA user_version = 22;")
        .expect("fixture retains the schema 22 project data");
    daemon = agent::start(&home);
    agent::wait_ready(&home);
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("version");
    assert_eq!(version, 25);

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
    {
        let conn = rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
        conn.execute_batch(
            "DROP TABLE personal_preferences;
             DROP TABLE removed_task_operations;
             DROP TABLE task_removals;
             ALTER TABLE tasks DROP COLUMN archived;
             ALTER TABLE tasks DROP COLUMN archive_revision;
             DROP TABLE task_brief_edits;
             ALTER TABLE task_events DROP COLUMN base_commit;
             ALTER TABLE task_events DROP COLUMN checkout_dirty;
             ALTER TABLE task_events DROP COLUMN path_references;
             PRAGMA user_version = 23;",
        )
        .expect("restore pre-migration schema with existing task records");
    }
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

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Synthetic",
            "-c",
            "user.email=synthetic@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .expect("run Git in fixture");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .expect("git output")
        .trim()
        .to_owned()
}

#[test]
fn task_resume_distinguishes_worktrees_and_keeps_conflicting_briefs() {
    let home = agent::home();
    let _daemon = agent::start(&home);
    agent::wait_ready(&home);
    let (root, first) = project(&home, "parallel");
    git(&root, &["init", "--quiet", "--template="]);
    std::fs::write(root.join("reference"), "synthetic").expect("reference");
    git(&root, &["add", "reference"]);
    git(&root, &["commit", "--quiet", "-m", "Initial"]);
    let base = git(&root, &["rev-parse", "HEAD"]);
    let second_root = home.join("second");
    git(
        &root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            second_root.to_str().expect("worktree"),
            &base,
        ],
    );
    let second = agent::bind(&home, &second_root, "parallel", "reviewer");
    let write = |cwd: &Path, binding: &str, verb: &str, payload: Value| {
        agent::session_run_stdin(
            &home,
            cwd,
            binding,
            &["agent", "memory", verb, "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    };
    let created = ok(write(
        &root,
        &first,
        "create",
        json!({
            "operation_id": Uuid::new_v4().to_string(), "title": "Parallel task", "goal": "Check a reference",
        }),
    ));
    let task = created["task_id"].as_str().expect("task");
    let listed = ok(agent::session_run_in(
        &home,
        &root,
        &first,
        &["agent", "memory", "list", "--json"],
    ));
    assert_eq!(listed["tasks"][0]["task_id"], task);
    let check = json!({
        "operation_id": Uuid::new_v4().to_string(), "task_id": task, "kind": "check",
        "text": "Checked the reference", "base_commit": base, "checkout_dirty": false,
        "references": ["reference"],
    });
    ok(write(&root, &first, "append", check.clone()));
    let mut other = check;
    other["operation_id"] = json!(Uuid::new_v4().to_string());
    other["text"] = json!("Independent progress");
    ok(write(&second_root, &second, "append", other));
    let resume = |cwd: &Path, binding: &str| {
        ok(agent::session_run_in(
            &home,
            cwd,
            binding,
            &["agent", "memory", "resume", "--task", task, "--json"],
        ))
    };
    git(
        &root,
        &["commit", "--quiet", "--allow-empty", "-m", "Advance"],
    );
    std::fs::remove_file(root.join("reference")).expect("remove synthetic reference");
    let resumed = resume(&root, &first);
    assert_eq!(resumed["checkout"]["state"], "dirty");
    assert_eq!(resumed["latest_check"], "needs_rerun");
    assert_eq!(
        resumed["events"][0]["verification"]["revision"],
        "other_worktree"
    );
    assert_eq!(resumed["events"][0]["author"]["binding_id"], second);
    assert_eq!(resumed["events"][1]["verification"]["revision"], "moved");
    assert_eq!(
        resumed["events"][1]["verification"]["unavailable_references"],
        json!(["reference"])
    );
    assert_eq!(
        resume(&second_root, &second)["latest_check"],
        "current_claim"
    );

    let mut edit = json!({
        "operation_id": Uuid::new_v4().to_string(), "task_id": task,
        "expected_revision": 1, "title": "Current brief", "goal": "Check the new revision",
    });
    assert_eq!(
        ok(write(&root, &first, "edit-brief", edit.clone()))["revision"],
        2
    );
    edit["operation_id"] = json!(Uuid::new_v4().to_string());
    edit["title"] = json!("Competing proposal");
    let rejected = write(&second_root, &second, "edit-brief", edit.clone());
    let rejected_body = agent::envelope(&rejected);
    error(rejected, "stale_revision");
    let retry = agent::envelope(&write(&second_root, &second, "edit-brief", edit));
    assert_eq!(retry["error"]["details"], rejected_body["error"]["details"]);
    let resumed = resume(&root, &first);
    assert_eq!(resumed["brief"]["title"], "Current brief");
    assert_eq!(resumed["brief_proposals"][0]["title"], "Competing proposal");
    assert_eq!(resumed["brief_proposals"][0]["binding_id"], second);
}

#[test]
fn opted_in_session_stages_only_its_selected_task_and_saves_once_at_stop() {
    let home = agent::home();
    let _daemon = agent::start(&home);
    agent::wait_ready(&home);
    let (root, binding) = project(&home, "capture");
    let (unrelated, other_binding) = project(&home, "capture-refused");
    let make_task = || {
        let input = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "title": "Turn capture",
            "goal": "Verify one approved checkpoint.",
        });
        ok(agent::session_run_stdin(
            &home,
            &root,
            &binding,
            &["agent", "memory", "create", "--stdin", "--json"],
            input.to_string().as_bytes(),
        ))["task_id"]
            .as_str()
            .expect("task ID")
            .to_owned()
    };
    let task = make_task();
    let another_task = make_task();
    let input = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "task_id": task,
        "kind": "progress",
        "text": "Bounded saved progress",
    });
    let stage = ["agent", "memory", "stage", "--stdin", "--json"];
    error(
        agent::session_run_stdin(&home, &root, &binding, &stage, input.to_string().as_bytes()),
        "capture_disabled",
    );
    error(
        agent::run_in(
            &home,
            &unrelated,
            &[
                "session",
                "launch",
                "--binding",
                &other_binding,
                "--capture-task",
                &task,
                "--",
                "true",
            ],
        ),
        "not_found",
    );
    std::fs::write(root.join("stage.json"), input.to_string()).expect("write staged update");
    let mut wrong = input.clone();
    wrong["task_id"] = json!(another_task);
    std::fs::write(root.join("wrong.json"), wrong.to_string()).expect("write unrelated update");

    let launch = [
        "session",
        "launch",
        "--binding",
        &binding,
        "--capture-task",
        &task,
        "--",
        "sh",
        "-eu",
        "-c",
        r#"
bin=$1
if "$bin" agent memory stage --stdin --json < wrong.json > wrong.out; then
    exit 1
fi
"$bin" agent memory stage --stdin --json < stage.json > staged.out
printf '%s' '{"hook_event_name":"SessionEnd"}' | "$bin" agent memory capture-stop --stdin
"$bin" agent memory capture-status --json > before.out
printf '%s' '{"hook_event_name":"Stop","transcript_path":"/excluded","last_assistant_message":"Excluded host text"}' | "$bin" agent memory capture-stop --stdin
"$bin" agent memory capture-status --json > after.out
"$bin" agent memory stage --stdin --json < stage.json > replay.out
printf '%s' '{"hook_event_name":"Stop"}' | "$bin" agent memory capture-stop --stdin
"$bin" agent memory capture-status --json > repeated.out
"#,
        "capture-fixture",
        env!("CARGO_BIN_EXE_postquay"),
    ];
    let result = agent::run_in(&home, &root, &launch);
    assert!(result.status.success(), "{result:?}");
    let stored = |name| {
        serde_json::from_slice::<Value>(&std::fs::read(root.join(name)).expect("capture output"))
            .expect("JSON capture result")
    };
    assert_eq!(stored("wrong.out")["error"]["code"], "invalid_payload");
    assert_eq!(stored("staged.out")["data"]["has_unsaved_summary"], true);
    assert!(stored("before.out")["data"]["latest_checkpoint"].is_null());
    assert_eq!(stored("after.out")["data"]["has_unsaved_summary"], false);
    assert_eq!(
        stored("after.out")["data"]["latest_checkpoint"],
        stored("repeated.out")["data"]["latest_checkpoint"]
    );
    let resumed = ok(agent::session_run_in(
        &home,
        &root,
        &binding,
        &["agent", "memory", "resume", "--task", &task, "--json"],
    ));
    let events = resumed["events"].as_array().expect("task history");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["text"], "Turn checkpoint\nBounded saved progress");
    assert!(!resumed.to_string().contains("Excluded host text"));
}

fn local_operator(home: &Path, command: &str, binding: Option<&str>, input: Value) -> Value {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    let mut request = json!({
        "version": 1, "request_id": Uuid::new_v4().to_string(), "command": command, "input": input,
    });
    if let Some(binding) = binding {
        request["binding"] = json!(binding);
    }
    let mut socket = UnixStream::connect(home.join("service.sock")).expect("operator socket");
    socket
        .write_all(request.to_string().as_bytes())
        .expect("request");
    socket.shutdown(Shutdown::Write).expect("close write side");
    let mut response = Vec::new();
    socket.read_to_end(&mut response).expect("response");
    serde_json::from_slice(&response).expect("operator response envelope")
}

#[test]
fn local_task_removal_and_personal_preferences_have_scoped_snapshots() {
    use std::io::Read;

    let home = agent::home();
    let mut daemon = agent::start(&home);
    agent::wait_ready(&home);
    let (root, binding) = project(&home, "controls");
    let (other_root, other_binding) = project(&home, "controls-unrelated");
    let create = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "title": "Redaction Task Fixture",
        "goal": "Redaction Goal Fixture",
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
    let task = ok(create_task())["task_id"]
        .as_str()
        .expect("task ID")
        .to_owned();
    let resume = ["agent", "memory", "resume", "--task", &task, "--json"];
    let control = |command, input| local_operator(&home, command, Some(&binding), input);
    let preference = |command, input| local_operator(&home, command, None, input);
    let archive = |archived, revision| {
        control(
            "task_operator_archive",
            json!({
                "task_id": task, "archived": archived, "archive_revision": revision,
            }),
        )
    };
    let remove = |revision, token| {
        control(
            "task_operator_remove",
            json!({
                "task_id": task, "archive_revision": revision, "confirmation": token,
            }),
        )
    };
    let save = |id: Option<&str>, value: &str, revision: i64, pinned: bool| {
        preference(
            "personal_preferences_save",
            json!({
                "preference_id": id, "name": "Review notes", "value": value,
                "expected_revision": revision, "pinned": pinned,
            }),
        )
    };
    let remove_pref = |id: &str, revision: i64| {
        preference(
            "personal_preferences_remove",
            json!({"preference_id": id, "revision": revision}),
        )
    };
    let saved = save(None, "Redaction Private Fixture", 0, false);
    let id = saved["data"]["preference_id"]
        .as_str()
        .expect("preference ID");
    assert_eq!(
        save(Some(id), "Redaction Edited Fixture", 1, true)["data"]["revision"],
        2
    );
    assert_eq!(remove_pref(id, 1)["error"]["code"], "stale_revision");
    let read = preference("personal_preferences_list", json!({}));
    assert_eq!(
        read["data"]["preferences"][0]["value"],
        "Redaction Edited Fixture"
    );
    assert_eq!(read["data"]["preferences"][0]["pinned"], true);
    let payload = ok(agent::session_run_in(&home, &root, &binding, &resume)).to_string();
    assert!(!payload.contains("Redaction Edited Fixture"));

    let bundle = home.join("diagnostics.json");
    ok(agent::run(
        &home,
        &[
            "doctor",
            "--bundle",
            bundle.to_str().expect("bundle"),
            "--json",
        ],
    ));
    let diagnostics = std::fs::read_to_string(bundle).expect("diagnostics bundle");
    for text in [
        "Redaction Task Fixture",
        "Redaction Goal Fixture",
        "Redaction Edited Fixture",
    ] {
        assert!(!diagnostics.contains(text));
    }

    let snapshot_dir = home.join("backup-point");
    ok(agent::run(
        &home,
        &[
            "self",
            "snapshot",
            "--out",
            snapshot_dir.to_str().expect("snapshot folder"),
            "--json",
        ],
    ));
    let snapshot = std::fs::read_dir(snapshot_dir)
        .expect("snapshot location")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "sqlite"))
        .expect("coherent SQLite snapshot");
    use std::os::unix::fs::DirBuilderExt;
    let restored_home = agent::home();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&restored_home)
        .expect("disposable restore directory");
    std::fs::copy(snapshot, restored_home.join("journal.sqlite")).expect("restore into empty home");
    let _restored = agent::start(&restored_home);
    agent::wait_ready(&restored_home);
    assert_eq!(
        local_operator(&restored_home, "personal_preferences_list", None, json!({}))["data"]["preferences"]
            [0]["value"],
        "Redaction Edited Fixture"
    );
    assert_eq!(
        ok(agent::session_run_in(
            &restored_home,
            &root,
            &binding,
            &resume
        ))["brief"]["title"],
        "Redaction Task Fixture"
    );

    assert_eq!(
        control("task_operator_remove_preview", json!({"task_id": task}))["error"]["code"],
        "task_active"
    );
    assert_eq!(archive(true, 0)["data"]["archive_revision"], 1);
    let archived_update = json!({
        "operation_id": Uuid::new_v4().to_string(), "task_id": task,
        "kind": "decision", "text": "Archived task should refuse this update.",
    });
    error(
        agent::session_run_stdin(
            &home,
            &root,
            &binding,
            &["agent", "memory", "append", "--stdin", "--json"],
            archived_update.to_string().as_bytes(),
        ),
        "task_archived",
    );
    let preview = control("task_operator_remove_preview", json!({"task_id": task}));
    assert_eq!(preview["data"]["event_count"], 1);
    assert_eq!(remove(1, "CANCEL")["error"]["code"], "invalid_payload");
    assert_eq!(archive(false, 1)["data"]["archive_revision"], 2);
    assert_eq!(archive(true, 2)["data"]["archive_revision"], 3);
    assert_eq!(remove(1, "REMOVE")["error"]["code"], "stale_revision");
    assert_eq!(remove(3, "REMOVE")["ok"], true);
    error(create_task(), "task_operation_removed");
    error(
        agent::session_run_in(&home, &root, &binding, &resume),
        "task_removed",
    );
    error(
        agent::session_run_in(&home, &other_root, &other_binding, &resume),
        "not_found",
    );

    assert_eq!(remove_pref(id, 2)["ok"], true);
    let renamed = save(None, "Replacement preference", 0, false);
    assert_ne!(renamed["data"]["preference_id"], id);
    assert_eq!(remove_pref(id, 1)["error"]["code"], "stale_revision");

    daemon.kill().expect("stop disposable daemon");
    daemon.wait().expect("reap disposable daemon");
    let mut stderr = String::new();
    daemon
        .stderr
        .take()
        .expect("daemon stderr")
        .read_to_string(&mut stderr)
        .expect("read log");
    assert!(!stderr.contains("Redaction Task Fixture"));
    assert!(!stderr.contains("Redaction Edited Fixture"));
}
