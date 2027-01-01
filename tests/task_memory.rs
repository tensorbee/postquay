//! F-070 through the normal CLI, disposable daemon and approved bindings.
#![cfg(unix)]

#[path = "support/agent.rs"]
mod agent;
#[path = "support/git.rs"]
mod fixture_git;

use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

fn private_state() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("private task journal")
}

#[track_caller]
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

fn remove_claim_recovery_schema(db: &rusqlite::Connection) {
    db.execute_batch(
        "DROP TRIGGER claim_leases_recovery_insert;
         DROP TRIGGER claim_leases_recovery_update;
         DROP TRIGGER claim_effects_recovery_insert;
         DROP TRIGGER claim_effects_recovery_update;
         DROP INDEX claim_leases_recovery_order;
         DROP INDEX claim_effects_recovery_order;
         ALTER TABLE claim_leases DROP COLUMN recovery_seen_epoch;
         ALTER TABLE claim_effect_intents DROP COLUMN recovery_seen_epoch;
         DROP TABLE claim_recovery_epoch;",
    )
    .expect("remove claim recovery from the historical fixture");
}

#[test]
fn task_memory_survives_migration_and_kill_and_stays_in_its_project() {
    let state = private_state();
    let home = state.path();
    let mut daemon = agent::start(home);
    agent::wait_ready(home);
    let (root, binding) = project(home, "original");
    let (other, other_binding) = project(home, "unrelated");

    daemon.kill().expect("stop for the previous-schema fixture");
    daemon.wait().expect("reap daemon");
    let db = rusqlite::Connection::open(home.join("journal.sqlite")).expect("journal");
    db.busy_timeout(std::time::Duration::from_secs(5))
        .expect("busy timeout");
    remove_claim_recovery_schema(&db);
    db.execute_batch("DROP TRIGGER content_policy_sign_in_changed;
                 DROP TABLE channel_content_policy_snapshots;
                 DROP TRIGGER fleet_snapshot_sign_in_changed;
                 DROP TABLE fleet_snapshots;
                 DROP TABLE review_receipts;
                 DROP TABLE review_events;
                 DROP TABLE review_findings;
                 DROP TABLE review_passes;
                 DROP TABLE review_threads;
                 DROP TABLE shared_task_retirement_local; DROP TABLE shared_task_outbox; DROP TABLE shared_task_received; DROP TABLE shared_task_cursors; DROP TABLE task_publications; DROP TABLE personal_preferences; DROP TABLE removed_task_operations; DROP TABLE task_removals; DROP TABLE task_brief_edits; DROP TABLE task_events; DROP TABLE tasks; PRAGMA user_version = 22;")
        .expect("fixture retains the schema 22 project data");
    daemon = agent::start(home);
    agent::wait_ready(home);
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("version");
    assert_eq!(version, 34);

    let create = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "title": "Synthetic task",
        "goal": "Record the next validation step",
    });
    let create_task = || {
        agent::session_run_stdin(
            home,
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
            home,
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
            home,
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
        agent::session_run_in(home, &other, &other_binding, &resume),
        "not_found",
    );
    error(agent::run(home, &resume), "session_required");

    daemon
        .kill()
        .expect("abrupt daemon stop after acknowledgement");
    daemon.wait().expect("reap daemon");
    {
        let conn = rusqlite::Connection::open(home.join("journal.sqlite")).expect("open journal");
        remove_claim_recovery_schema(&conn);
        conn.execute_batch(
            "DROP TRIGGER content_policy_sign_in_changed;
                 DROP TABLE channel_content_policy_snapshots;
                 DROP TRIGGER fleet_snapshot_sign_in_changed;
                 DROP TABLE fleet_snapshots;
                 DROP TABLE review_receipts;
                 DROP TABLE review_events;
                 DROP TABLE review_findings;
                 DROP TABLE review_passes;
                 DROP TABLE review_threads;
                 DROP TABLE shared_task_retirement_local; DROP TABLE shared_task_outbox; DROP TABLE shared_task_received; DROP TABLE shared_task_cursors; DROP TABLE task_publications; DROP TABLE personal_preferences;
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
    let _daemon = agent::start(home);
    agent::wait_ready(home);
    assert_eq!(ok(append_at(&root, &binding, &append)), append_receipt);
    let recovered = ok(agent::session_run_in(home, &root, &binding, &resume));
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
    let latest = ok(agent::session_run_in(home, &root, &binding, &resume));
    assert_eq!(latest["events"].as_array().expect("first page").len(), 16);
    let before = latest["next_before"].as_i64().expect("cursor").to_string();
    let earlier = ok(agent::session_run_in(
        home,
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
    let output = fixture_git::fixture(root)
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
    let state = private_state();
    let home = state.path();
    let mut daemon = agent::start(home);
    agent::wait_ready(home);
    let (root, first) = project(home, "parallel");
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
    let second = agent::bind(home, &second_root, "parallel", "reviewer");
    let write = |cwd: &Path, binding: &str, verb: &str, payload: Value| {
        agent::session_run_stdin(
            home,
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
        home,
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
            home,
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

    ok(write(
        &root,
        &first,
        "append",
        json!({
            "operation_id": Uuid::new_v4().to_string(), "task_id":task, "kind":"blocker",
            "text":"The fixture must be reopened.",
        }),
    ));
    for number in 0..18 {
        ok(write(
            &root,
            &first,
            "append",
            json!({
                "operation_id":Uuid::new_v4().to_string(), "task_id":task, "kind":"progress",
                "text":format!("Synthetic progress {number}"),
            }),
        ));
    }
    let head = git(&root, &["rev-parse", "HEAD"]);
    let review = ok(agent::session_run_stdin(
        home, &root, &first, &["agent", "review", "request", "--stdin", "--json"],
        json!({
            "operation_id":Uuid::new_v4().to_string(), "reviewer":"reviewer", "task_id":task,
            "target":{"repository":"synthetic","base":base,"head":head,"scope":"Check task recovery."},
        }).to_string().as_bytes(),
    ));
    let review_id = review["review_id"].as_str().unwrap();
    let pass_id = review["pass_id"].as_str().unwrap();
    ok(agent::session_run_stdin(
        home, &second_root, &second, &["agent", "review", "finding", "--stdin", "--json"],
        json!({
            "operation_id":Uuid::new_v4().to_string(), "review_id":review_id, "pass":1, "pass_id":pass_id,
            "action":{"summary":"Synthetic unresolved finding."},
        }).to_string().as_bytes(),
    ));
    let focused = |cwd: &Path, binding: &str| {
        ok(agent::session_run_in(
            home,
            cwd,
            binding,
            &[
                "agent",
                "memory",
                "resume",
                "--task",
                task,
                "--focused",
                "--json",
            ],
        ))["focused_briefing"]
            .clone()
    };
    daemon.kill().expect("interrupt the workstation daemon");
    daemon.wait().expect("reap the interrupted daemon");
    let _recovered = agent::start(home);
    agent::wait_ready(home);
    let started = std::time::Instant::now();
    let legacy = resume(&root, &first);
    let legacy_elapsed = started.elapsed();
    let started = std::time::Instant::now();
    let packet = focused(&root, &first);
    let focused_elapsed = started.elapsed();
    let legacy_json = legacy.to_string();
    let focused_json = packet.to_string();
    let facts = [
        "Check the new revision",
        "The fixture must be reopened.",
        "Synthetic unresolved finding.",
        "Checked the reference",
    ];
    let retained = |view: &str| facts.iter().filter(|fact| view.contains(**fact)).count();
    let unrelated = |view: &str| {
        view.matches("Synthetic progress ").count()
            + usize::from(view.contains("Competing proposal"))
    };
    assert_eq!(retained(&focused_json), facts.len());
    assert!(unrelated(&focused_json) < unrelated(&legacy_json));
    eprintln!(
        "local resume pilot legacy: facts={} unrelated={} bytes={} us={}; focused: facts={} unrelated={} bytes={} us={}",
        retained(&legacy_json),
        unrelated(&legacy_json),
        legacy_json.len(),
        legacy_elapsed.as_micros(),
        retained(&focused_json),
        unrelated(&focused_json),
        focused_json.len(),
        focused_elapsed.as_micros(),
    );
    assert_eq!(packet, focused(&root, &first));
    assert_eq!(packet["items"][0]["text"], "Check the new revision");
    assert_eq!(packet["items"][1]["kind"], "blocker");
    assert!(packet["items"].as_array().unwrap().iter().any(|item| {
        item["kind"] == "check"
            && item["applicability"] == "stale"
            && item["unavailable_references"] == json!(["reference"])
    }));
    assert!(packet.to_string().contains("Synthetic unresolved finding."));
    assert!(
        packet["continue_with"]
            .as_array()
            .unwrap()
            .iter()
            .any(|read| read == "task_resume")
    );
    assert!(!packet.to_string().contains("Competing proposal"));
    assert!(packet.to_string().len() < 24 * 1024);
    let revision = packet["context_revision"].as_str().unwrap();
    let preview = |cwd: &Path, binding: &str| {
        ok(agent::session_run_in(
            home,
            cwd,
            binding,
            &[
                "agent",
                "memory",
                "resume",
                "--task",
                task,
                "--preview",
                "--revision",
                revision,
                "--explain-omissions",
                "--json",
            ],
        ))
    };
    let db = rusqlite::Connection::open(home.join("journal.sqlite")).unwrap();
    let counts = || {
        db.query_row(
            "SELECT (SELECT count(*) FROM messages),(SELECT count(*) FROM task_events)",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap()
    };
    let before = counts();
    let same = preview(&root, &first);
    assert_eq!(same["preview"], true);
    assert_eq!(same["revision_matches"], true);
    assert_eq!(same["focused_briefing"], packet);
    assert!(
        same["omissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["reason"] == "packet_limit")
    );
    assert_eq!(counts(), before);
    ok(write(
        &root,
        &first,
        "append",
        json!({
            "operation_id":Uuid::new_v4().to_string(), "task_id":task,
            "kind":"blocker", "text":"Repeat the changed fixture.",
        }),
    ));
    let advanced = preview(&root, &first);
    assert_eq!(advanced["revision_matches"], false);
    assert_ne!(advanced["focused_briefing"]["context_revision"], revision);
    let guest = home.join("unrelated-task-reviewer");
    std::fs::create_dir(&guest).unwrap();
    let not_participant = agent::bind(home, &guest, "parallel", "guest");
    let unreviewed = focused(&guest, &not_participant);
    assert!(!unreviewed.to_string().contains(review_id));
    assert!(
        !preview(&guest, &not_participant)
            .to_string()
            .contains(review_id)
    );
    error(
        agent::session_run_in(
            home,
            &guest,
            &not_participant,
            &[
                "agent", "memory", "resume", "--task", task, "--review", review_id, "--json",
            ],
        ),
        "not_found",
    );
}

#[test]
fn opted_in_session_stages_only_its_selected_task_and_saves_once_at_stop() {
    let state = private_state();
    let home = state.path();
    let _daemon = agent::start(home);
    agent::wait_ready(home);
    let (root, binding) = project(home, "capture");
    let (unrelated, other_binding) = project(home, "capture-refused");
    let make_task = || {
        let input = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "title": "Turn capture",
            "goal": "Verify one approved checkpoint.",
        });
        ok(agent::session_run_stdin(
            home,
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
        agent::session_run_stdin(home, &root, &binding, &stage, input.to_string().as_bytes()),
        "capture_disabled",
    );
    error(
        agent::run_in(
            home,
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
    let result = agent::run_in(home, &root, &launch);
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
        home,
        &root,
        &binding,
        &["agent", "memory", "resume", "--task", &task, "--json"],
    ));
    let events = resumed["events"].as_array().expect("task history");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["text"], "Turn checkpoint\nBounded saved progress");
    assert!(!resumed.to_string().contains("Excluded host text"));
}

#[test]
fn local_task_removal_and_personal_preferences_have_scoped_snapshots() {
    use std::io::Read;

    let state = private_state();
    let home = state.path();
    let mut daemon = agent::start(home);
    agent::wait_ready(home);
    let (root, binding) = project(home, "controls");
    let (other_root, other_binding) = project(home, "controls-unrelated");
    let create = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "title": "Redaction Task Fixture",
        "goal": "Redaction Goal Fixture",
    });
    let create_task = || {
        agent::session_run_stdin(
            home,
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
    let control = |command, input| agent::local_operator(home, command, Some(&binding), input);
    let preference = |command, input| agent::local_operator(home, command, None, input);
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
    let read = ok(agent::run(home, &["preferences", "list", "--json"]));
    assert_eq!(read["preferences"][0]["value"], "Redaction Edited Fixture");
    assert_eq!(read["preferences"][0]["pinned"], true);
    let payload = ok(agent::session_run_in(home, &root, &binding, &resume)).to_string();
    assert!(!payload.contains("Redaction Edited Fixture"));

    let bundle = home.join("diagnostics.json");
    ok(agent::run(
        home,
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
        home,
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
    let restored_state = private_state();
    let restored_home = restored_state.path();
    std::fs::copy(snapshot, restored_home.join("journal.sqlite")).expect("restore into empty home");
    let _restored = agent::start(restored_home);
    agent::wait_ready(restored_home);
    assert_eq!(
        agent::local_operator(restored_home, "personal_preferences_list", None, json!({}))["data"]
            ["preferences"][0]["value"],
        "Redaction Edited Fixture"
    );
    assert_eq!(
        ok(agent::session_run_in(
            restored_home,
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
            home,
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
        agent::session_run_in(home, &root, &binding, &resume),
        "task_removed",
    );
    error(
        agent::session_run_in(home, &other_root, &other_binding, &resume),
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

#[test]
fn local_mcp_reuses_the_scoped_memory_operations() {
    let state = private_state();
    let home = state.path();
    let daemon = agent::start(home);
    agent::wait_ready(home);
    let (root, binding) = project(home, "mcp-project");
    let (other, other_binding) = project(home, "outside-mcp");
    let create = |working: &Path, scope: &str| {
        ok(agent::session_run_stdin(
            home, working, scope,
            &["agent", "memory", "create", "--stdin", "--json"],
            json!({"operation_id": Uuid::new_v4().to_string(), "title": "MCP fixture", "goal": "Save one decision"})
                .to_string().as_bytes(),
        ))
    };
    let task = create(&root, &binding)["task_id"].clone();
    let unrelated = create(&other, &other_binding)["task_id"].clone();
    let append = json!({
        "operation_id": Uuid::new_v4().to_string(), "task_id": task, "kind": "decision", "text": "Saved across both interfaces",
    });
    let rpc = |id, method, params: Value| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let requests = [
        rpc(1, "initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"}})),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        rpc(2, "tools/list", json!({})),
        rpc(3, "tools/call", json!({"name": "postquay_memory_append", "arguments": append})),
        rpc(4, "tools/call", json!({"name": "postquay_memory_resume", "arguments": {"task_id": task}})),
        rpc(5, "tools/call", json!({"name": "postquay_memory_resume", "arguments": {"task_id": unrelated}})),
    ].map(|request| request.to_string()).join("\n") + "\n";
    let refused = agent::run_stdin(home, &root, &["agent", "mcp"], requests.as_bytes());
    assert_eq!(refused.status.code(), Some(5));
    assert!(refused.stdout.is_empty());
    let detached = agent::run_stdin(
        home,
        &root,
        &[
            "session",
            "launch",
            "--binding",
            &binding,
            "--",
            "sh",
            "-c",
            "exec 3<&-; unset POSTQUAY_SESSION_PID; exec \"$1\" agent mcp",
            "sh",
            env!("CARGO_BIN_EXE_postquay"),
        ],
        requests.as_bytes(),
    );
    assert_eq!(detached.status.code(), Some(5));
    assert!(detached.stdout.is_empty());

    let output = agent::session_run_stdin(
        home,
        &root,
        &binding,
        &["agent", "mcp"],
        requests.as_bytes(),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON-RPC reply"))
        .collect();
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        replies[1]["result"]["tools"]
            .as_array()
            .expect("MCP tools")
            .iter()
            .filter(|tool| tool["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("postquay_memory_")))
            .count(),
        4
    );
    let payload = |reply: usize| {
        serde_json::from_str::<Value>(
            replies[reply]["result"]["content"][0]["text"]
                .as_str()
                .expect("tool payload"),
        )
        .expect("JSON content")
    };
    assert_eq!(replies[2]["result"]["isError"], false);
    assert_eq!(replies[3]["result"]["isError"], false);
    assert_eq!(replies[4]["result"]["isError"], true);
    assert_eq!(payload(4)["code"], "not_found");
    let cli_write = ok(agent::session_run_stdin(
        home,
        &root,
        &binding,
        &["agent", "memory", "append", "--stdin", "--json"],
        append.to_string().as_bytes(),
    ));
    assert_eq!(payload(2), cli_write);
    let cli_read = ok(agent::session_run_in(
        home,
        &root,
        &binding,
        &[
            "agent",
            "memory",
            "resume",
            "--task",
            task.as_str().expect("task id"),
            "--json",
        ],
    ));
    assert_eq!(payload(3), cli_read);
    drop(daemon);
}

#[test]
fn review_requests_pin_targets_and_replay_one_notice() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let state = private_state();
    let home = state.path();
    let gate = private_state();
    let real_git = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("locate Git");
    assert!(real_git.status.success());
    let git_path = String::from_utf8(real_git.stdout).expect("Git path");
    let shim = gate.path().join("git");
    std::fs::write(
        &shim,
        r#"#!/bin/sh
if [ -e "$PQ_REVIEW_PROBE_DIR/hold" ]; then
  : >"$PQ_REVIEW_PROBE_DIR/entered"
  while [ -e "$PQ_REVIEW_PROBE_DIR/hold" ]; do sleep 0.025; done
fi
exec "$PQ_REVIEW_FIXTURE_GIT" "$@"
"#,
    )
    .expect("synthetic Git probe");
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700))
        .expect("executable Git probe");
    let search_path = std::env::join_paths(
        std::iter::once(gate.path().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .expect("disposable search path");
    let _daemon = agent::ServiceGuard::new(
        agent::command(home, &["service", "start"])
            .env("PATH", search_path)
            .env("PQ_REVIEW_PROBE_DIR", gate.path())
            .env("PQ_REVIEW_FIXTURE_GIT", git_path.trim())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start review fixture"),
    );
    agent::wait_ready(home);
    let (root, first) = project(home, "review-test");
    git(&root, &["init", "--quiet", "--template="]);
    std::fs::write(root.join("change.txt"), "initial").expect("initial file");
    git(&root, &["add", "change.txt"]);
    git(&root, &["commit", "--quiet", "-m", "Initial"]);
    let base = git(&root, &["rev-parse", "HEAD"]);
    std::fs::write(root.join("change.txt"), "proposed").expect("proposed change");
    git(&root, &["commit", "--quiet", "-am", "Proposed"]);
    let head = git(&root, &["rev-parse", "HEAD"]);
    let reviewer_root = home.join("reviewer");
    git(
        &root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            reviewer_root.to_str().unwrap(),
            &head,
        ],
    );
    let second = agent::bind(home, &reviewer_root, "review-test", "reviewer");
    let (foreign, unrelated) = project(home, "unrelated-review");
    let request = |input: &Value| {
        agent::session_run_stdin(
            home,
            &root,
            &first,
            &["agent", "review", "request", "--stdin", "--json"],
            input.to_string().as_bytes(),
        )
    };
    let input = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "reviewer": "reviewer",
        "target": {"repository": "synthetic", "base":base, "head":head, "scope":"Read the change."},
    });
    let db = rusqlite::Connection::open(home.join("journal.sqlite")).expect("journal");
    db.busy_timeout(std::time::Duration::from_secs(5))
        .expect("busy timeout");
    db.execute_batch(
        "CREATE TRIGGER refuse_review_notice BEFORE INSERT ON messages
         WHEN NEW.subject LIKE 'Review requested %'
         BEGIN SELECT RAISE(ABORT, 'injected notice failure'); END;",
    )
    .expect("install write failure");
    error(request(&input), "journal_error");
    for table in ["review_threads", "review_passes", "review_receipts"] {
        let count: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("check rollback");
        assert_eq!(count, 0, "{table}");
    }
    db.execute_batch("DROP TRIGGER refuse_review_notice")
        .expect("restore notice writes");
    let receipt = ok(request(&input));
    let replay = ok(request(&input));
    assert_eq!(receipt["review_id"], replay["review_id"]);
    assert_eq!(receipt["thread_id"], replay["thread_id"]);
    assert_eq!(replay["replayed"], true);
    let notice_delivery = |operation: &Value| {
        db.query_row(
            "SELECT count(*) FROM wake_records w JOIN outbox o
               ON o.channel_id = w.channel_id AND o.message_id = w.message_id
             WHERE o.operation_id = ?1 AND w.binding_id = ?2 AND w.notified_at IS NOT NULL",
            rusqlite::params![operation.as_str().unwrap(), second],
            |row| row.get::<_, i64>(0),
        )
        .expect("wake delivery count")
    };
    assert_eq!(notice_delivery(&receipt["review_id"]), 1);
    let mut changed = input.clone();
    changed["target"]["scope"] = json!("Different scope");
    error(request(&changed), "operation_conflict");
    let id = receipt["review_id"].as_str().expect("review ID");
    let args = ["agent", "review", "show", "--id", id, "--json"];
    error(
        agent::session_run_in(home, &foreign, &unrelated, &args),
        "not_found",
    );
    let inbox = ok(agent::session_run_in(
        home,
        &reviewer_root,
        &second,
        &["agent", "inbox", "--json"],
    ));
    let notices = inbox["messages"].as_array().unwrap();
    assert_eq!(
        notices
            .iter()
            .filter(|message| message.to_string().contains(id))
            .count(),
        1,
        "{inbox}"
    );
    git(
        &root,
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "Move the branch",
        ],
    );
    let while_git_is_held = |run: &(dyn Fn() -> std::process::Output + Sync),
                             before_release: &dyn Fn()| {
        let hold = gate.path().join("hold");
        let entered = gate.path().join("entered");
        let _ = std::fs::remove_file(&entered);
        std::fs::write(&hold, "").expect("hold Git observation");
        std::thread::scope(|scope| {
            let review = scope.spawn(run);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !entered.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let (send, received) = std::sync::mpsc::sync_channel(1);
            scope.spawn(move || {
                let _ = send.send(agent::run(home, &["service", "status"]));
            });
            let status = received.recv_timeout(Duration::from_millis(1_000));
            if entered.exists() && status.is_ok() {
                before_release();
            }
            std::fs::remove_file(&hold).expect("release Git observation");
            assert!(entered.exists(), "the daemon accepted no Git observation");
            assert!(
                status
                    .expect("unrelated status should reply while Git is held")
                    .status
                    .success()
            );
            review.join().expect("review")
        })
    };
    let view = ok(while_git_is_held(
        &|| agent::session_run_in(home, &reviewer_root, &second, &args),
        &|| (),
    ));
    assert_eq!(view["target"]["revision"]["head"], head);
    assert_eq!(view["target_state"], "available");

    let mut missing = input.clone();
    missing["operation_id"] = json!(Uuid::new_v4().to_string());
    missing["target"]["head"] = json!("f".repeat(40));
    let missing = ok(request(&missing));
    let view = ok(agent::session_run_in(
        home,
        &reviewer_root,
        &second,
        &[
            "agent",
            "review",
            "show",
            "--id",
            missing["review_id"].as_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(view["target_state"], "target_unavailable");
    assert!(view["verdict"].is_null());

    let mut dirty = input;
    dirty["operation_id"] = json!(Uuid::new_v4().to_string());
    dirty["target"]["head"] = json!(git(&root, &["rev-parse", "HEAD"]));
    dirty["target"]["working_tree"] = json!({"include_untracked":["draft.txt"]});
    std::fs::write(root.join("draft.txt"), "draft").expect("included untracked file");
    let dirty = ok(request(&dirty));
    let args = [
        "agent",
        "review",
        "show",
        "--id",
        dirty["review_id"].as_str().unwrap(),
        "--json",
    ];
    let dirty_view = ok(agent::session_run_in(home, &reviewer_root, &second, &args));
    assert_eq!(dirty_view["target_state"], "available");
    let dirty_export = agent::run_in(
        home,
        &reviewer_root,
        &[
            "review",
            "export",
            "--id",
            dirty["review_id"].as_str().unwrap(),
            "--pass",
            "1",
        ],
    );
    assert!(dirty_export.status.success(), "{dirty_export:?}");
    let fingerprint = dirty_view["target"]["fingerprint"]
        .as_str()
        .expect("working-tree fingerprint");
    assert!(
        String::from_utf8_lossy(&dirty_export.stdout)
            .contains(&format!("Local working-tree diff `{fingerprint}`"))
    );
    std::fs::write(root.join("draft.txt"), "changed").expect("changed untracked file");
    assert_eq!(
        ok(agent::session_run_in(home, &reviewer_root, &second, &args))["target_state"],
        "target_stale"
    );
    let write = |cwd: &Path, binding: &str, verb: &str, payload: &Value| {
        agent::session_run_stdin(
            home,
            cwd,
            binding,
            &["agent", "review", verb, "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    };
    let payload = |review_id: &str, pass: i64, action: Value| {
        let view = ok(agent::session_run_in(
            home,
            &reviewer_root,
            &second,
            &[
                "agent",
                "review",
                "show",
                "--id",
                review_id,
                "--pass",
                &pass.to_string(),
                "--json",
            ],
        ));
        let expected = &view["pass_id"];
        assert!(expected.is_string());
        json!({
            "operation_id":Uuid::new_v4().to_string(), "review_id":review_id, "pass":pass,
            "pass_id":expected,"action":action,
        })
    };

    for (review, target) in [
        (&missing, "f".repeat(40)),
        (&dirty, git(&root, &["rev-parse", "HEAD"])),
    ] {
        let request = payload(
            review["review_id"].as_str().unwrap(),
            1,
            json!({
                "head":target,"result":"clean","evidence":"Target is absent or stale.",
            }),
        );
        error(
            write(&reviewer_root, &second, "verdict", &request),
            "target_unavailable",
        );
    }
    let finding = payload(
        id,
        1,
        json!({
            "summary":"Verify the new message is meaningful.","path":"change.txt","line":1,"side":"head",
        }),
    );
    let mut stale = finding.clone();
    stale["pass_id"] = json!(Uuid::new_v4().to_string());
    error(
        write(&reviewer_root, &second, "finding", &stale),
        "stale_revision",
    );
    let first_finding = ok(write(&reviewer_root, &second, "finding", &finding));
    let repeated = ok(write(&reviewer_root, &second, "finding", &finding));
    assert_eq!(first_finding["finding_id"], repeated["finding_id"]);
    let finding_id = first_finding["finding_id"].as_str().unwrap();
    let clean_a = payload(
        id,
        1,
        json!({"head":head,"result":"clean","evidence":"One finding remains."}),
    );
    error(write(&root, &first, "verdict", &clean_a), "not_found");
    error(
        write(&reviewer_root, &second, "verdict", &clean_a),
        "operation_conflict",
    );
    let revise = payload(
        id,
        1,
        json!({"head":head,"result":"changes_requested","evidence":"The change needs a more descriptive message."}),
    );
    ok(write(&reviewer_root, &second, "verdict", &revise));

    std::fs::write(root.join("change.txt"), "verified fix").expect("fix file");
    git(&root, &["commit", "--quiet", "-am", "Fix"]);
    let fixed = git(&root, &["rev-parse", "HEAD"]);
    let next_target =
        json!({"repository":"synthetic","base":base,"head":fixed,"scope":"Check the fix."});
    let rerequest = payload(
        id,
        1,
        json!({"target":next_target,"evidence":"Updated the message."}),
    );
    let pass_two = ok(write(&root, &first, "rerequest", &rerequest));
    assert_eq!(pass_two["pass"], 2);
    assert_eq!(pass_two["thread_id"], receipt["thread_id"]);
    let replay = ok(write(&root, &first, "rerequest", &rerequest));
    assert_eq!(replay["thread_id"], pass_two["thread_id"]);
    assert_eq!(replay["replayed"], true);
    assert_eq!(notice_delivery(&pass_two["notice_id"]), 1);
    error(
        write(
            &root,
            &first,
            "rerequest",
            &payload(id, 1, rerequest["action"].clone()),
        ),
        "stale_revision",
    );
    let active_args = ["agent", "review", "show", "--id", id, "--json"];
    let active = ok(agent::session_run_in(
        home,
        &reviewer_root,
        &second,
        &active_args,
    ));
    assert_eq!(active["pass"], 2);
    assert!(active["verdict"].is_null());
    assert_eq!(active["findings"][0]["state"], "awaiting_verification");
    let clean = payload(
        id,
        2,
        json!({"head":fixed,"result":"clean","evidence":"Reviewed the fixed diff."}),
    );
    error(
        write(&reviewer_root, &second, "verdict", &clean),
        "operation_conflict",
    );
    ok(write(
        &reviewer_root,
        &second,
        "assess",
        &payload(
            id,
            2,
            json!({
                "finding_id": finding_id.to_ascii_uppercase(), "state":"verified", "evidence":"Checked the final message at the selected head.",
            }),
        ),
    ));
    let session_file = gate.path().join("session.json");
    let denied = while_git_is_held(
        &|| {
            agent::run_stdin(
                home,
                &reviewer_root,
                &[
                    "session",
                    "launch",
                    "--binding",
                    &second,
                    "--",
                    "sh",
                    "-ec",
                    r#""$1" agent context --json >"$2"
exec "$1" agent review verdict --stdin --json"#,
                    "review-verdict-fixture",
                    env!("CARGO_BIN_EXE_postquay"),
                    session_file.to_str().unwrap(),
                ],
                clean.to_string().as_bytes(),
            )
        },
        &|| {
            let context: Value =
                serde_json::from_slice(&std::fs::read(&session_file).unwrap()).unwrap();
            let session = context["context"]["session_id"].as_str().unwrap();
            assert!(
                agent::run(home, &["session", "revoke", session])
                    .status
                    .success()
            );
        },
    );
    error(denied, "session_revoked");
    ok(write(&reviewer_root, &second, "verdict", &clean));
    let active = ok(agent::session_run_in(
        home,
        &reviewer_root,
        &second,
        &active_args,
    ));
    assert_eq!(active["verdict"]["head"], fixed);
    assert_eq!(active["verdict"]["result"], "clean");
    assert_eq!(active["findings"][0]["state"], "verified");
    assert_eq!(
        active["findings"][0]["assessment"]["author"]["name"],
        "reviewer"
    );
    let historical = ok(agent::session_run_in(
        home,
        &reviewer_root,
        &second,
        &[
            "agent", "review", "show", "--id", id, "--pass", "1", "--json",
        ],
    ));
    assert_eq!(historical["verdict"]["result"], "changes_requested");
    assert_eq!(historical["verdict"]["head"], head);
    assert_eq!(historical["findings"][0]["state"], "open");

    let message = |cwd: &Path, binding: &str, verb: &str, input: Value| {
        ok(agent::session_run_stdin(
            home,
            cwd,
            binding,
            &["agent", verb, "--stdin", "--json"],
            input.to_string().as_bytes(),
        ))
    };
    let answered = message(
        &reviewer_root,
        &second,
        "reply",
        json!({
            "operation_id": Uuid::new_v4().to_string(), "parent_id": receipt["thread_id"],
            "kind":"answer","body":"The ordinary conversation is settled.",
        }),
    );
    message(
        &root,
        &first,
        "resolve",
        json!({
            "operation_id":Uuid::new_v4().to_string(),"parent_id":answered["message_id"],"body":"Closing the conversation.",
        }),
    );
    let reopen = payload(id, 2, json!({"target":next_target}));
    let third = ok(write(&root, &first, "rerequest", &reopen));
    assert_eq!(third["pass"], 3);
    assert_ne!(third["thread_id"], receipt["thread_id"]);
    assert_eq!(
        ok(write(&root, &first, "rerequest", &reopen))["thread_id"],
        third["thread_id"]
    );

    let late = ok(request(
        &json!({ "operation_id":Uuid::new_v4().to_string(),"reviewer":"reviewer","target":{"repository":"synthetic","base":base,"head":head,"scope":"Check the initial pass."} }),
    ));
    let late_id = late["review_id"].as_str().unwrap();
    ok(write(
        &root,
        &first,
        "rerequest",
        &payload(late_id, 1, json!({"target":next_target})),
    ));
    let early_clean = payload(
        late_id,
        1,
        json!({"head":head,"result":"clean","evidence":"Checked the original pass."}),
    );
    assert_eq!(
        ok(write(&reviewer_root, &second, "verdict", &early_clean))["historical"],
        true
    );
    let late_current = ok(agent::session_run_in(
        home,
        &reviewer_root,
        &second,
        &["agent", "review", "show", "--id", late_id, "--json"],
    ));
    assert_eq!(late_current["pass"], 2);
    assert!(late_current["verdict"].is_null());
    let queue = ok(agent::session_run_in(
        home,
        &reviewer_root,
        &second,
        &["agent", "review", "list", "--json"],
    ));
    let rows = queue["reviews"].as_array().unwrap();
    assert_eq!(rows.iter().filter(|row| row["review_id"] == id).count(), 1);
    assert!(rows.iter().any(|row| row["review_id"] == id
        && row["status"] == "awaiting_re_review"
        && row["head"] == fixed));
    assert!(
        rows.iter()
            .any(|row| row["review_id"] == missing["review_id"] && row["status"] == "blocked")
    );
    let operator_queue = ok(agent::run_in(
        home,
        &reviewer_root,
        &["review", "list", "--json"],
    ));
    assert_eq!(operator_queue["reviews"], queue["reviews"]);
    let first_pass = ok(agent::run_in(
        home,
        &reviewer_root,
        &["review", "show", "--id", id, "--pass", "1", "--json"],
    ));
    assert_eq!(first_pass["target"]["revision"]["head"], head);
    assert_eq!(first_pass["status"], "changes_requested");
    let export = agent::run_in(
        home,
        &reviewer_root,
        &["review", "export", "--id", id, "--pass", "1"],
    );
    assert!(export.status.success(), "{export:?}");
    let markdown = String::from_utf8(export.stdout).expect("Markdown export");
    assert!(markdown.contains(&format!("Head `{head}`")));
    assert!(markdown.contains("Changes requested"));
    assert!(markdown.contains(&format!("Finding `{finding_id}` by reviewer (pass 1)")));
    assert!(markdown.contains("Location change.txt head line 1"));
    assert!(!markdown.contains(&fixed));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_stop_with_an_unanswered_launcher_reports_a_failed_checkpoint() {
    use std::io::Write;
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    use std::process::Stdio;

    let home = tempfile::tempdir_in("/tmp").expect("short socket path");
    let pid = std::process::id().to_string();
    let endpoint = home.path().join(format!("r{pid}"));
    let listener = UnixListener::bind(&endpoint).expect("disposable launcher endpoint");
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))
        .expect("private launcher endpoint");

    for event in ["SessionEnd", "Stop"] {
        let mut child =
            agent::command(home.path(), &["agent", "memory", "capture-stop", "--stdin"])
                .env("POSTQUAY_SESSION_PID", &pid)
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("run stop hook");
        let (mut stream, _) = listener.accept().expect("launcher connection");
        // Trigger an IPC receive failure without waiting for a real hook timeout.
        stream.write_all(&[b'x'; 256]).expect("oversized reply");
        drop(stream);
        write!(
            child.stdin.take().expect("stdin"),
            r#"{{"hook_event_name":"{event}"}}"#
        )
        .expect("hook event");
        let output = child.wait_with_output().expect("hook result");
        assert_eq!(output.status.success(), event != "Stop", "{output:?}");
        if event == "Stop" {
            assert!(String::from_utf8_lossy(&output.stderr).contains("memory append"));
        }
    }
}

#[test]
fn operator_cli_creates_resumes_and_removes_a_task_in_its_bound_folder() {
    let state = private_state();
    let home = state.path();
    let _daemon = agent::start(home);
    agent::wait_ready(home);
    let (root, binding) = project(home, "cli-tasks");
    let (other, _) = project(home, "cli-unrelated");
    let read = |args: &[&str]| agent::run_in(home, &root, args);
    let write = |verb: &str, input: Value| {
        agent::run_stdin(
            home,
            &root,
            &["task", verb, "--stdin", "--json"],
            input.to_string().as_bytes(),
        )
    };
    let create = json!({
        "operation_id": Uuid::new_v4().to_string(),
        "title": "Operator task fixture",
        "goal": "Verify task recovery from the CLI",
    });
    let created = ok(write("create", create.clone()));
    assert_eq!(ok(write("create", create))["task_id"], created["task_id"]);
    let id = created["task_id"].as_str().expect("task ID");
    assert_eq!(ok(read(&["task", "list"]))["tasks"][0]["task_id"], id);
    let resume = ["task", "resume", "--id", id, "--json"];
    assert_eq!(ok(read(&resume))["brief"]["title"], "Operator task fixture");
    error(agent::run_in(home, &other, &resume), "not_found");
    error(
        agent::session_run_in(home, &root, &binding, &resume),
        "operator_forbidden",
    );
    error(read(&["task", "remove-preview", "--id", id]), "task_active");
    let archived = ok(write(
        "archive",
        json!({"task_id": id, "archived": true, "archive_revision": 0}),
    ));
    let preview = ok(read(&["task", "remove-preview", "--id", id]));
    assert_eq!(preview["archive_revision"], archived["archive_revision"]);
    let remove = |confirmation| {
        write(
            "remove",
            json!({
                "task_id": id,
                "archive_revision": preview["archive_revision"],
                "confirmation": confirmation,
            }),
        )
    };
    assert!(!remove("CANCEL").status.success());
    assert_eq!(ok(read(&resume))["task_id"], id);
    assert_eq!(ok(remove("REMOVE"))["task_id"], id);
    error(read(&resume), "task_removed");
}

#[test]
fn startup_briefing_deduplicates_versioned_host_callbacks_and_recovers_after_abort() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let state = private_state();
    let home = state.path();
    let _daemon = agent::start(home);
    agent::wait_ready(home);
    let (root, binding) = project(home, "startup-brief");
    let create = |goal: &str| {
        let created = ok(agent::session_run_stdin(
            home, &root, &binding, &["agent", "memory", "create", "--stdin", "--json"],
            json!({"operation_id":Uuid::new_v4().to_string(),"title":"Synthetic startup","goal":goal})
                .to_string().as_bytes(),
        ));
        created["task_id"].as_str().unwrap().to_owned()
    };
    let first = create("Recover the first synthetic task.");
    let second = create("Recover the other synthetic task.");
    let hosts = private_state();
    let fixture = r#"#!/bin/sh
bin=$1
host=$2
mode=$3
task=$4
if [ "$mode" = revoke ]; then
    read -r go || exit 1
fi
event() {
    printf '{"hook_event_name":"SessionStart","session_id":"%s","source":"%s","transcript_path":"ignored-fixture"}' "$1" "$2" |
        "$bin" agent briefing-start --host "$host"
}
event 77a68e59-3be8-4d12-bc52-84ec7d1fcd46 startup
event 77a68e59-3be8-4d12-bc52-84ec7d1fcd46 resume
event 77a68e59-3be8-4d12-bc52-84ec7d1fcd46 compact
event 3658e64d-576c-4629-8bde-e21523fdba55 resume
if [ "$mode" = change ]; then
    printf '{"task_id":"%s","operation_id":"415b6901-2c4c-4b9f-9ded-0166b85a114e","kind":"blocker","text":"Renewed fixture blocker"}' "$task" |
        "$bin" agent memory append --stdin --json >/dev/null || exit 1
    event 77a68e59-3be8-4d12-bc52-84ec7d1fcd46 resume
fi
if [ "$mode" = abort ]; then
    kill -KILL $$
fi
"#;
    for name in ["codex", "claude"] {
        let target = hosts.path().join(name);
        std::fs::write(&target, fixture).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let launch = |program: &str, host: &str, task: Option<&str>, mode: &str| {
        let mut args = vec!["session", "launch", "--binding", &binding];
        if let Some(task) = task {
            args.extend(["--brief-task", task]);
        }
        let path = hosts.path().join(program);
        args.extend([
            "--",
            path.to_str().unwrap(),
            env!("CARGO_BIN_EXE_postquay"),
            host,
            mode,
            task.unwrap_or_default(),
        ]);
        let mut command = agent::command(home, &args);
        command.current_dir(&root).stdin(Stdio::piped());
        command
    };
    let lines = |stdout: &[u8]| {
        std::str::from_utf8(stdout)
            .unwrap()
            .lines()
            .map(|row| serde_json::from_str::<Value>(row).unwrap())
            .collect::<Vec<_>>()
    };
    let context = |row: &Value| {
        row["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    // The callback shape matches codex-cli 0.179.0 and Claude Code 2.1.358.
    // These local fixture processes exercise the adapter without model traffic.
    let aborted = launch("codex", "codex", Some(&first), "abort")
        .output()
        .unwrap();
    assert!(!aborted.status.success());
    let first_lines = lines(&aborted.stdout);
    assert!(context(&first_lines[0]).contains("Recover the first synthetic task."));
    assert_eq!(first_lines[1..], [json!({}), json!({}), json!({})]);
    let resumed = launch("claude", "claude-code", Some(&second), "change")
        .output()
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    let second_lines = lines(&resumed.stdout);
    assert!(context(&second_lines[0]).contains("Recover the other synthetic task."));
    assert_eq!(second_lines[1..4], [json!({}), json!({}), json!({})]);
    assert!(context(&second_lines[4]).contains("Renewed fixture blocker"));

    let disabled = launch("codex", "codex", None, "").output().unwrap();
    assert!(disabled.status.success());
    assert_eq!(lines(&disabled.stdout), vec![json!({}); 4]);
    let mut revoked = launch("claude", "claude-code", Some(&second), "revoke")
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut announce = String::new();
    BufReader::new(revoked.stderr.take().unwrap())
        .read_line(&mut announce)
        .unwrap();
    let info: Value = serde_json::from_str(&announce).unwrap();
    ok(agent::run(
        home,
        &["session", "revoke", info["session_id"].as_str().unwrap()],
    ));
    revoked
        .stdin
        .take()
        .unwrap()
        .write_all(b"continue\n")
        .unwrap();
    let ended = revoked.wait_with_output().unwrap();
    assert_eq!(lines(&ended.stdout), vec![json!({}); 4]);

    let manual = ok(agent::session_run_in(
        home,
        &root,
        &binding,
        &[
            "agent",
            "memory",
            "resume",
            "--task",
            &second,
            "--focused",
            "--json",
        ],
    ));
    assert!(manual.to_string().contains("Renewed fixture blocker"));
}
