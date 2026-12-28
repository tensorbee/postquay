//! Local journal schema 20 migration through the real `postquay service start`
//! binary. The detailed migration unit tests live in `src/journal.rs`; this
//! test proves the checked-in schema-1 fixture upgrades in place to schema 20,
//! stays at version 19 across restarts and creates no plaintext profile sidecar.

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn home() -> TempHome {
    TempHome::new()
}

/// Removes the disposable state directory on success and failure.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new() -> Self {
        let id = Uuid::new_v4().to_string();
        let path = scratch::dir(format!("pq-journal-{}-{}", std::process::id(), &id[..8]));
        fs::create_dir_all(&path).expect("state dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
        }
        Self { path }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl std::ops::Deref for TempHome {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TempHome {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/journal_schema1.sqlite")
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        .output()
        .expect("run postquay")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

struct ServiceGuard(Child);

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn start(home: &Path) -> ServiceGuard {
    ServiceGuard(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "start"])
            .env("POSTQUAY_HOME", home)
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
        if envelope(&output)["data"]["state"].as_str() == Some("running") {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready");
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
    assert!(run(home, &["service", "stop"]).status.success());
    wait_exit(&mut guard.0);
}

fn version(database: &Path) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version")
}

fn profiles_empty(database: &Path) -> bool {
    let connection = rusqlite::Connection::open(database).expect("open database");
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='profiles')",
            [],
            |row| row.get(0),
        )
        .expect("profiles table");
    if !exists {
        return false;
    }
    let count: i64 = connection
        .query_row("SELECT count(*) FROM profiles", [], |row| row.get(0))
        .expect("profiles count");
    count == 0
}

#[test]
fn upgrades_the_schema_one_fixture_and_keeps_version_nineteen_across_restarts() {
    let home = home();
    let database = home.join("journal.sqlite");
    fs::copy(fixture(), &database).expect("copy fixture");
    assert_eq!(version(&database), 1);

    let guard = start(&home);
    wait_ready(&home);
    stop(&home, guard);

    assert_eq!(version(&database), 20);
    assert!(profiles_empty(&database));
    {
        let connection = rusqlite::Connection::open(&database).expect("open database");
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='held_drafts')",
                [],
                |row| row.get(0),
            )
            .expect("held_drafts table");
        assert!(exists, "held_drafts must exist after the schema 7 upgrade");
        let index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='held_drafts_by_channel')",
                [],
                |row| row.get(0),
            )
            .expect("index");
        assert!(index);
        let held_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='held_drafts'",
                [],
                |row| row.get(0),
            )
            .expect("held_drafts sql");
        assert!(
            held_sql.contains("channel_detached"),
            "schema 11 rebuilds held_drafts with the detach reason"
        );
        let consent: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('outbox')
                 WHERE name IN ('allow_queue','queued_at','uncertain_since','payload')",
                [],
                |row| row.get(0),
            )
            .expect("outbox columns");
        assert_eq!(consent, 4);
        for table in ["spool_files", "message_attachments"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("spool table");
            assert!(exists, "{table} must exist after the schema 8 upgrade");
        }
        let spool_index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='spool_by_scope')",
                [],
                |row| row.get(0),
            )
            .expect("spool index");
        assert!(spool_index);
        let spool_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('spool_files')
                 WHERE name IN ('spool_id','channel_id','profile_id','name','size_bytes',
                                'sha256','state','created_at','staged_at')",
                [],
                |row| row.get(0),
            )
            .expect("spool columns");
        assert_eq!(spool_columns, 9);
        let attachment_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('message_attachments')
                 WHERE name IN ('attachment_index','origin','name','size_bytes','sha256',
                                'spool_id','blob_id','cache_path','verification_state',
                                'error','verified_at','created_at')",
                [],
                |row| row.get(0),
            )
            .expect("attachment columns");
        assert_eq!(attachment_columns, 12);
        let upload_exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table'
                 AND name='upload_progress')",
                [],
                |row| row.get(0),
            )
            .expect("upload_progress table");
        assert!(
            upload_exists,
            "upload_progress must exist after the schema 9 upgrade"
        );
        let upload_index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='upload_progress_by_operation')",
                [],
                |row| row.get(0),
            )
            .expect("upload_progress index");
        assert!(upload_index);
        let download_offset: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('message_attachments')
                 WHERE name = 'download_offset'",
                [],
                |row| row.get(0),
            )
            .expect("download_offset column");
        assert_eq!(download_offset, 1);
        for table in ["claim_leases", "claim_effect_intents"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("claim table");
            assert!(exists, "{table} must exist after the schema 10 upgrade");
        }
        for index in [
            "claim_leases_by_channel",
            "claim_leases_by_message",
            "claim_effect_intents_by_message",
        ] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
                    [index],
                    |row| row.get(0),
                )
                .expect("claim index");
            assert!(exists, "{index} must exist after the schema 10 upgrade");
        }
        for column in ["detached_at", "cache_cleared_at"] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('channels') WHERE name = ?1",
                    [column],
                    |row| row.get(0),
                )
                .expect("channel column");
            assert_eq!(
                present, 1,
                "{column} must exist after the schema 11 upgrade"
            );
        }
        let quarantine: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table'
                 AND name='sync_quarantine')",
                [],
                |row| row.get(0),
            )
            .expect("sync_quarantine table");
        assert!(
            quarantine,
            "sync_quarantine must exist after the schema 12 upgrade"
        );
        let quarantine_index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='sync_quarantine_by_channel')",
                [],
                |row| row.get(0),
            )
            .expect("sync_quarantine index");
        assert!(quarantine_index);
        let trims: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table'
                 AND name='local_trims')",
                [],
                |row| row.get(0),
            )
            .expect("local_trims table");
        assert!(trims, "local_trims must exist after the schema 13 upgrade");
        for (table, columns) in [
            (
                "messages",
                &["remote_seq", "evicted_at", "eviction_reason"][..],
            ),
            ("channels", &["retention_revision"][..]),
        ] {
            for column in columns {
                let present: i64 = connection
                    .query_row(
                        &format!(
                            "SELECT count(*) FROM pragma_table_info('{table}') WHERE name = ?1"
                        ),
                        [column],
                        |row| row.get(0),
                    )
                    .expect("schema 13 column");
                assert_eq!(
                    present, 1,
                    "{table}.{column} must exist after the schema 13 upgrade"
                );
            }
        }
        let trim_index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='local_trims_by_channel')",
                [],
                |row| row.get(0),
            )
            .expect("local_trims index");
        assert!(trim_index);
        let held_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='held_drafts'",
                [],
                |row| row.get(0),
            )
            .expect("held_drafts sql");
        assert!(
            held_sql.contains("thread_retired"),
            "schema 14 rebuilds held_drafts with the retirement reason"
        );
        let applied_revision: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('channels')
                 WHERE name = 'retirement_applied_revision'",
                [],
                |row| row.get(0),
            )
            .expect("schema 14 column");
        assert_eq!(
            applied_revision, 1,
            "channels.retirement_applied_revision must exist after the schema 14 upgrade"
        );
        let snapshot: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table'
                 AND name='coordination_snapshot')",
                [],
                |row| row.get(0),
            )
            .expect("snapshot table");
        assert!(!snapshot, "F-038 adds no local table");
        for table in ["retention_policies", "retention_policy_audit"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("schema 15 table");
            assert!(exists, "{table} must exist after the schema 15 upgrade");
        }
        let audit_index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='retention_policy_audit_by_channel')",
                [],
                |row| row.get(0),
            )
            .expect("schema 15 index");
        assert!(audit_index);
        for table in ["wake_settings", "wake_records"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("schema 16 table");
            assert!(exists, "{table} must exist after the schema 16 upgrade");
        }
        for index in ["wake_records_by_binding", "wake_records_by_channel"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
                    [index],
                    |row| row.get(0),
                )
                .expect("schema 16 index");
            assert!(exists, "{index} must exist after the schema 16 upgrade");
        }
        let settings_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('wake_settings')
                 WHERE name IN ('binding_id','channel_id','agent_id','enabled','host',
                                'launcher_program','launcher_args_json','coalesce_seconds',
                                'rate_limit_per_hour','max_runtime_seconds','verified_at',
                                'last_wake_at','updated_at')",
                [],
                |row| row.get(0),
            )
            .expect("wake_settings columns");
        assert_eq!(settings_columns, 13);
        let record_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('wake_records')
                 WHERE name IN ('channel_id','message_id','agent_id','binding_id',
                                'received_at','notified_at','wake_requested_at',
                                'session_started_at','claimed_at','handled_at',
                                'wake_outcome','failure_class','coalesced','updated_at')",
                [],
                |row| row.get(0),
            )
            .expect("wake_records columns");
        assert_eq!(record_columns, 14);
        let settings_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='wake_settings'",
                [],
                |row| row.get(0),
            )
            .expect("wake_settings sql");
        for check in [
            "coalesce_seconds BETWEEN 10 AND 3600",
            "rate_limit_per_hour BETWEEN 1 AND 60",
            "max_runtime_seconds BETWEEN 5 AND 3600",
        ] {
            assert!(
                settings_sql.contains(check),
                "schema 16 keeps the bound check {check}"
            );
        }
        let record_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='wake_records'",
                [],
                |row| row.get(0),
            )
            .expect("wake_records sql");
        assert!(
            record_sql.contains("wake_outcome IS NULL OR wake_outcome IN"),
            "schema 16 constrains the wake outcome"
        );
        assert!(
            record_sql.contains("coalesced INTEGER NOT NULL DEFAULT 0"),
            "schema 16 keeps the coalesced counter"
        );
        for table in ["legacy_attachments", "legacy_ingest", "legacy_publish"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("schema 17 table");
            assert!(exists, "{table} must exist after the schema 17 upgrade");
        }
        let publish_index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='legacy_publish_by_state')",
                [],
                |row| row.get(0),
            )
            .expect("schema 17 index");
        assert!(publish_index);
        let attachment_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('legacy_attachments')
                 WHERE name IN ('channel_id','share_root','role','role_map_json',
                                'legacy_channel_id','protocol_version','poll_interval_ms',
                                'state','freeze_reason','attached_at','last_scan_at',
                                'last_publish_at','last_error','updated_at')",
                [],
                |row| row.get(0),
            )
            .expect("legacy_attachments columns");
        assert_eq!(attachment_columns, 14);
        let ingest_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('legacy_ingest')
                 WHERE name IN ('channel_id','legacy_message_id','message_id',
                                'sender_role','manifest_digest','ingested_at')",
                [],
                |row| row.get(0),
            )
            .expect("legacy_ingest columns");
        assert_eq!(ingest_columns, 6);
        let publish_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('legacy_publish')
                 WHERE name IN ('channel_id','message_id','state','attempts',
                                'last_error','created_at','updated_at','published_at')",
                [],
                |row| row.get(0),
            )
            .expect("legacy_publish columns");
        assert_eq!(publish_columns, 8);
        let attachments_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_attachments'",
                [],
                |row| row.get(0),
            )
            .expect("legacy_attachments sql");
        assert!(
            attachments_sql.contains("poll_interval_ms BETWEEN 250 AND 60000"),
            "schema 17 bounds the poll interval"
        );
        assert!(
            attachments_sql.contains("state IN ('idle','running','frozen','retired')"),
            "schema 17 constrains the attachment state"
        );
        let publish_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_publish'",
                [],
                |row| row.get(0),
            )
            .expect("legacy_publish sql");
        assert!(
            publish_sql.contains("state IN ('pending','published','failed','held')"),
            "schema 17 constrains the publish state"
        );
        for table in ["legacy_import_batches", "legacy_import_messages"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("schema 18 table");
            assert!(exists, "{table} must exist after the schema 18 upgrade");
        }
        let import_index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='legacy_import_messages_by_batch')",
                [],
                |row| row.get(0),
            )
            .expect("schema 18 index");
        assert!(import_index);
        let batch_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('legacy_import_batches')
                 WHERE name IN ('batch_id','channel_id','legacy_channel_id','share_root',
                                'role_map_json','state','started_at','finished_at',
                                'message_count','attachment_count','bytes',
                                'unresolved_count','honoured_retirements','ordered_digest',
                                'has_more','last_error')",
                [],
                |row| row.get(0),
            )
            .expect("legacy_import_batches columns");
        assert_eq!(batch_columns, 16);
        let import_message_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('legacy_import_messages')
                 WHERE name IN ('channel_id','legacy_message_id','message_id','thread_id',
                                'parent_id','sender_role','recipient_role',
                                'legacy_created_at','manifest_digest','manifest_json',
                                'batch_id','imported_at')",
                [],
                |row| row.get(0),
            )
            .expect("legacy_import_messages columns");
        assert_eq!(import_message_columns, 12);
        let batch_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table'
                 AND name='legacy_import_batches'",
                [],
                |row| row.get(0),
            )
            .expect("legacy_import_batches sql");
        assert!(
            batch_sql.contains("state IN ('running','complete','partial','abandoned')"),
            "schema 18 constrains the batch state"
        );
        let import_message_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table'
                 AND name='legacy_import_messages'",
                [],
                |row| row.get(0),
            )
            .expect("legacy_import_messages sql");
        assert!(
            import_message_sql.contains("length(manifest_json) BETWEEN 2 AND 65536"),
            "schema 18 bounds the stored manifest bytes"
        );
        assert!(
            import_message_sql
                .contains("REFERENCES legacy_import_batches(batch_id) ON DELETE RESTRICT"),
            "schema 18 keeps a provenance row from losing its batch"
        );
    }

    // Schema 19: the cutover state machine and its content-free quarantine.
    {
        let connection = rusqlite::Connection::open(&database).expect("open database");
        for table in ["legacy_cutovers", "legacy_quarantine"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("schema 19 table");
            assert!(exists, "{table} must exist after the schema 19 upgrade");
        }
        let index: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                 AND name='legacy_cutover_one_open')",
                [],
                |row| row.get(0),
            )
            .expect("schema 19 index");
        assert!(index);
        let cutover_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('legacy_cutovers')
                 WHERE name IN ('cutover_id','channel_id','legacy_channel_id','share_root',
                                'role','role_map_json','state','plan_at',
                                'plan_message_count','plan_ordered_digest','freeze_at',
                                'freeze_message_count','freeze_ordered_digest',
                                'delta_batch_id','parity_at','parity_report_json',
                                'activated_at','rolled_back_at','rollback_export_dir',
                                'rollback_report_json','rollback_reason','updated_at')",
                [],
                |row| row.get(0),
            )
            .expect("legacy_cutovers columns");
        assert_eq!(cutover_columns, 22);
        let quarantine_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('legacy_quarantine')
                 WHERE name IN ('cutover_id','item_id','item_kind','reason',
                                'detail_json','recorded_at')",
                [],
                |row| row.get(0),
            )
            .expect("legacy_quarantine columns");
        assert_eq!(quarantine_columns, 6);
        let cutover_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_cutovers'",
                [],
                |row| row.get(0),
            )
            .expect("legacy_cutovers sql");
        assert!(
            cutover_sql.contains(
                "state IN ('planned','frozen','delta_imported','parity_ok','active','rolled_back')"
            ),
            "schema 19 constrains the cutover state"
        );
        assert!(
            cutover_sql.contains("REFERENCES legacy_import_batches(batch_id) ON DELETE RESTRICT"),
            "schema 19 keeps a delta batch referenced"
        );
        let index_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name='legacy_cutover_one_open'",
                [],
                |row| row.get(0),
            )
            .expect("legacy_cutover_one_open sql");
        assert!(index_sql.contains("WHERE state <> 'rolled_back'"));
    }

    for _ in 0..2 {
        let guard = start(&home);
        wait_ready(&home);
        stop(&home, guard);
        assert_eq!(version(&database), 20);
        assert!(profiles_empty(&database));
    }

    let names: Vec<String> = fs::read_dir(&home)
        .expect("read state dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    for name in &names {
        assert!(
            !name.contains("profile"),
            "unexpected profile sidecar {name}"
        );
    }
    assert!(!home.join("profiles.json").exists());
    assert!(database.exists());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn refuses_a_newer_unversioned_or_incomplete_journal() {
    // Newer schema.
    let newer = home();
    let database = newer.join("journal.sqlite");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 21;")
            .expect("version");
    }
    let output = run(&newer, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    assert_eq!(
        version(&database),
        21,
        "the refusal must not modify the database"
    );
    let _ = fs::remove_dir_all(&newer);

    // Unversioned but nonempty.
    let unversioned = home();
    let database = unversioned.join("journal.sqlite");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("CREATE TABLE unrelated (x INTEGER);")
            .expect("table");
    }
    let output = run(&unversioned, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    let _ = fs::remove_dir_all(&unversioned);

    // Version 2 without the profiles table.
    let incomplete = home();
    let database = incomplete.join("journal.sqlite");
    fs::copy(fixture(), &database).expect("copy fixture");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 2;")
            .expect("version");
    }
    let output = run(&incomplete, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    assert_eq!(
        version(&database),
        2,
        "an incomplete version 2 must be refused without migration"
    );
    let _ = fs::remove_dir_all(&incomplete);

    // Version 3 without the channel profile columns.
    let incomplete_three = home();
    let database = incomplete_three.join("journal.sqlite");
    fs::copy(fixture(), &database).expect("copy fixture");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch(
                "CREATE TABLE profiles (
                    profile_id TEXT PRIMARY KEY NOT NULL CHECK (length(profile_id) = 36),
                    name TEXT NOT NULL UNIQUE
                );
                PRAGMA user_version = 3;",
            )
            .expect("version");
    }
    let output = run(&incomplete_three, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    assert_eq!(
        version(&database),
        3,
        "an incomplete version 3 must be refused without migration"
    );
    let _ = fs::remove_dir_all(&incomplete_three);

    // Version 6 without the sync cursor table or membership origin.
    let incomplete_six = home();
    let database = incomplete_six.join("journal.sqlite");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 6;")
            .expect("version");
    }
    let output = run(&incomplete_six, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    assert_eq!(
        version(&database),
        6,
        "an incomplete version 6 must be refused without migration"
    );
    let _ = fs::remove_dir_all(&incomplete_six);

    // Version 7 without the queue columns, held-draft table or index.
    let incomplete_seven = home();
    let database = incomplete_seven.join("journal.sqlite");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 7;")
            .expect("version");
    }
    let output = run(&incomplete_seven, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    assert_eq!(
        version(&database),
        7,
        "an incomplete version 7 must be refused without migration"
    );
    let _ = fs::remove_dir_all(&incomplete_seven);

    // Version 8 without the spool tables or scope index.
    let incomplete_eight = home();
    let database = incomplete_eight.join("journal.sqlite");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 8;")
            .expect("version");
    }
    let output = run(&incomplete_eight, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    assert_eq!(
        version(&database),
        8,
        "an incomplete version 8 must be refused without migration"
    );
    let _ = fs::remove_dir_all(&incomplete_eight);

    // Version 10 without the detach columns.
    let incomplete_ten = home();
    let database = incomplete_ten.join("journal.sqlite");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 10;")
            .expect("version");
    }
    let output = run(&incomplete_ten, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    assert_eq!(
        version(&database),
        10,
        "an incomplete version 10 must be refused without migration"
    );
    let _ = fs::remove_dir_all(&incomplete_ten);

    // Version 18 without the import batch table, provenance table or index.
    let incomplete_eighteen = home();
    let database = incomplete_eighteen.join("journal.sqlite");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 18;")
            .expect("version");
    }
    let output = run(&incomplete_eighteen, &["service", "start"]);
    assert!(!output.status.success());
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("journal_error")
    );
    assert_eq!(
        version(&database),
        18,
        "an incomplete version 18 must be refused without migration"
    );
    let _ = fs::remove_dir_all(&incomplete_eighteen);
}

#[cfg(unix)]
#[test]
fn self_snapshot_copies_schema_nineteen_without_writing() {
    use std::os::unix::fs::PermissionsExt;

    let home = home();
    let database = home.join("journal.sqlite");
    fs::copy(fixture(), &database).expect("copy fixture");
    let guard = start(&home);
    wait_ready(&home);
    stop(&home, guard);

    assert_eq!(version(&database), 20);
    let source_before = fs::read(&database).expect("read source");
    let events_before = {
        let connection = rusqlite::Connection::open(&database).expect("open database");
        connection
            .query_row("SELECT count(*) FROM events", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("events count")
    };

    let output = run(&home, &["self", "snapshot", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["data"]["schema_version"].as_i64(), Some(20));
    let snapshot_id = value["data"]["snapshot_id"].as_str().expect("snapshot id");
    assert!(Uuid::parse_str(snapshot_id).is_ok());
    let size_bytes = value["data"]["size_bytes"].as_u64().expect("size");
    assert!(size_bytes > 0);
    let sha256 = value["data"]["sha256"].as_str().expect("sha256");
    assert_eq!(sha256.len(), 64);
    assert!(
        sha256
            .chars()
            .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
    );

    let snapshots = home.join("snapshots");
    let files: Vec<PathBuf> = fs::read_dir(&snapshots)
        .expect("snapshots dir")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("sqlite"))
        .collect();
    assert_eq!(files.len(), 1);
    let snapshot = &files[0];
    let mode = fs::metadata(snapshot)
        .expect("snapshot metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "snapshot must be owner-only");

    {
        use sha2::{Digest, Sha256};
        let bytes = fs::read(snapshot).expect("read snapshot");
        assert_eq!(bytes.len() as u64, size_bytes);
        assert_eq!(format!("{:x}", Sha256::digest(&bytes)), sha256);
        let connection = rusqlite::Connection::open(snapshot).expect("open snapshot");
        let snapshot_version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("user_version");
        assert_eq!(snapshot_version, 20);
        let quick_check: String = connection
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .expect("quick_check");
        assert_eq!(quick_check, "ok");
        let snapshot_events: i64 = connection
            .query_row("SELECT count(*) FROM events", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("events count");
        assert_eq!(snapshot_events, events_before);
    }

    let index_path = snapshots.join("index.json");
    let index_mode = fs::metadata(&index_path)
        .expect("index metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(index_mode, 0o600, "index must be owner-only");
    let index: Value =
        serde_json::from_slice(&fs::read(&index_path).expect("read index")).expect("parse index");
    assert_eq!(index["format_version"].as_u64(), Some(1));
    let entries = index["snapshots"].as_array().expect("snapshots array");
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    let keys: Vec<&str> = entry
        .as_object()
        .expect("entry object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        vec![
            "created_at",
            "schema_version",
            "sha256",
            "size_bytes",
            "snapshot_id"
        ],
        "the index entry is content-free"
    );
    assert_eq!(entry["snapshot_id"].as_str(), Some(snapshot_id));
    assert_eq!(entry["schema_version"].as_i64(), Some(20));

    assert_eq!(fs::read(&database).expect("read source"), source_before);
    assert_eq!(version(&database), 20);
    let events_after = {
        let connection = rusqlite::Connection::open(&database).expect("open database");
        connection
            .query_row("SELECT count(*) FROM events", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("events count")
    };
    assert_eq!(
        events_after, events_before,
        "snapshot writes no journal row"
    );

    let custom = home.join("custom-snapshots");
    let output = run(
        &home,
        &[
            "self",
            "snapshot",
            "--out",
            custom.to_str().expect("custom path"),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(custom.join("index.json").is_file());
    let custom_files = fs::read_dir(&custom)
        .expect("custom dir")
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|value| value.to_str()) == Some("sqlite"))
        .count();
    assert_eq!(custom_files, 1);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn self_snapshot_refuses_a_missing_or_newer_journal() {
    let missing = home();
    let output = run(&missing, &["self", "snapshot", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("not_found")
    );
    let _ = fs::remove_dir_all(&missing);

    let newer = home();
    let database = newer.join("journal.sqlite");
    {
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 21;")
            .expect("version");
    }
    let output = run(&newer, &["self", "snapshot", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        envelope(&output)["error"]["code"].as_str(),
        Some("schema_newer")
    );
    assert_eq!(
        version(&database),
        21,
        "the refusal must not modify the journal"
    );
    let _ = fs::remove_dir_all(&newer);
}

#[test]
fn the_update_state_adds_no_journal_table_or_migration() {
    let home = home();
    let database = home.join("journal.sqlite");
    fs::copy(fixture(), &database).expect("copy fixture");
    let guard = start(&home);
    wait_ready(&home);
    stop(&home, guard);
    assert_eq!(version(&database), 20);
    let connection = rusqlite::Connection::open(&database).expect("open database");
    let update_tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table'
             AND (name LIKE '%update%' OR name LIKE '%release%' OR name LIKE '%rollback%')",
            [],
            |row| row.get(0),
        )
        .expect("update table count");
    assert_eq!(
        update_tables, 0,
        "F-062 must keep update state in files, not migration 20"
    );
    let max_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version");
    assert_eq!(max_version, 20);
}
