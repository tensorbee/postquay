//! F-041 purge preview, request, race, resumable job and honest report on the
//! real `postquay serve` binary.
//!
//! Synthetic accounts, one-use invites and disposable databases only.
//! No real identity provider, channel, message, backup or credential is
//! contacted. Time is moved only by editing a stopped server's SQLite fixture
//! (S7-R11); no production clock override exists.

mod support;

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::server::{
    OrganisationSeed, TestServer, approve, config_text, get, invite, post, post_once,
    private_tempdir, wait_until_ready,
};

const ORG: &str = "88888888-8888-4888-8888-888888888888";
const ORG_TWO: &str = "89898989-8989-4989-8989-898989898989";

fn start(lifecycle: &str) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG,
            name: "Pilot",
            admin: "subject-a",
        },
        OrganisationSeed {
            id: ORG_TWO,
            name: "Other",
            admin: "subject-e",
        },
    ];
    let mut text = config_text(directory.path(), "127.0.0.1:0", &seeds);
    if !lifecycle.is_empty() {
        text.push_str("\n[lifecycle]\n");
        text.push_str(lifecycle);
        text.push('\n');
    }
    std::fs::write(&config, text).expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange(server: &TestServer, subject: &str, organisation: &str) -> Value {
    let body = json!({
        "invite": invite(server.address, subject, organisation),"device": {"hostname_label": "synthetic-host", "platform": "linux"},
    });
    let (status, value) = post(server.address, "/v1/auth/exchange", &body, None);
    assert_eq!(status, 200, "exchange failed: {value}");
    value
}

fn access(value: &Value) -> String {
    value["access_token"]
        .as_str()
        .expect("access token")
        .to_owned()
}

fn create_channel(server: &TestServer, token: &str, name: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/channels",
        &json!({"name": name, "agent": "infra"}),
        Some(token),
    );
    assert_eq!(status, 201, "channel creation failed: {body}");
    body
}

fn create_session(server: &TestServer, token: &str, channel_id: &str, agent_id: &str) -> String {
    let (status, body) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
        Some(token),
    );
    assert_eq!(status, 201, "session creation failed: {body}");
    body["session_id"].as_str().expect("session id").to_owned()
}

fn add_member(server: &TestServer, admin_token: &str, subject: &str) {
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "name": subject,
        }),
        Some(admin_token),
    );
    assert_eq!(status, 201, "add member failed: {body}");
}

fn join(
    server: &TestServer,
    admin_token: &str,
    channel_id: &str,
    subject: &str,
    agent_name: &str,
) -> (String, String) {
    add_member(server, admin_token, subject);
    let value = exchange(server, subject, ORG);
    let token = access(&value);
    let account_id = value["account"]["account_id"]
        .as_str()
        .expect("account id")
        .to_owned();
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({"intended_account_id": account_id, "agent_name": agent_name}),
        Some(admin_token),
    );
    assert_eq!(status, 201, "{invitation}");
    let invite = invitation["invite"].as_str().expect("invite");
    let rest = invite.strip_prefix("postquay://").expect("invite scheme");
    let (_origin, rest) = rest.split_once("/join/").expect("join path");
    let (invite_id, secret) = rest.split_once('#').expect("invite id and secret");
    let (status, redeemed) = post(
        server.address,
        "/v1/invitations/redeem",
        &json!({"invite_id": invite_id, "secret": secret}),
        Some(&token),
    );
    assert_eq!(status, 200, "{redeemed}");
    let agent_id = redeemed["agent_id"].as_str().expect("agent").to_owned();
    (token, agent_id)
}

fn publish_question(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    generation: i64,
    session_id: &str,
    recipient: &str,
) -> String {
    let message_id = uuid::Uuid::new_v4().to_string();
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": message_id,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": generation,
            "session_id": session_id,
            "kind": "question",
            "recipient": recipient,
            "subject": "synthetic work",
            "body": "synthetic content that must not leak",
        }),
        Some(token),
    );
    assert_eq!(status, 201, "question failed: {body}");
    message_id
}

struct OverrideSeed {
    proposal_id: String,
    override_id: String,
}

/// Drive one real applied F-035 override through the server routes. The
/// override sets `override_audit.proposal_id`, `transfer_proposals.override_id`
/// and `transition_previews.proposal_id`, which is the three-table FK cycle a
/// purge must break before deleting.
fn seed_override(server: &TestServer, admin_token: &str, channel_id: &str) -> OverrideSeed {
    let (_, member_agent) = join(server, admin_token, channel_id, "subject-b", "builder");
    // Somebody else asked; the work is held by the admin's `infra` agent, so
    // the override moves it to the member.
    let (asker_token, asker_agent) =
        join(server, admin_token, channel_id, "subject-asker", "asker");
    let asker_session = create_session(server, &asker_token, channel_id, &asker_agent);
    let work_id = publish_question(server, &asker_token, channel_id, 1, &asker_session, "infra");
    let (status, preview) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions/preview"),
        &json!({
            "action": "override",
            "target_agent_id": member_agent,
            "work_ids": [work_id],
            "reconcile_required": true,
        }),
        Some(admin_token),
    );
    assert_eq!(status, 200, "{preview}");
    let preview_id = preview["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let phrase = format!("OVERRIDE {}", &channel_id[..8]);
    let (status, overridden) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/transitions/override"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "preview_id": preview_id,
            "reason": "synthetic predecessor unavailable",
            "confirm": phrase,
            "reconcile_required": true,
        }),
        Some(admin_token),
    );
    assert_eq!(status, 201, "{overridden}");
    OverrideSeed {
        proposal_id: overridden["proposal_id"]
            .as_str()
            .expect("proposal id")
            .to_owned(),
        override_id: overridden["override_id"]
            .as_str()
            .expect("override id")
            .to_owned(),
    }
}

fn cycle_counts(server: &TestServer, channel_id: &str) -> (i64, i64, i64) {
    let connection = support::server::open_db(server.database());
    let audit: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM override_audit
             WHERE channel_id = ?1 AND proposal_id IS NOT NULL",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("override audit");
    let proposal: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM transfer_proposals
             WHERE channel_id = ?1 AND override_id IS NOT NULL",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("proposal");
    let preview: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM transition_previews
             WHERE channel_id = ?1 AND proposal_id IS NOT NULL",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("preview");
    (audit, proposal, preview)
}

fn publish_status(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    generation: i64,
    session_id: &str,
) {
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": generation,
            "session_id": session_id,
            "kind": "status",
            "subject": "synthetic status",
            "body": "synthetic content that must not leak",
        }),
        Some(token),
    );
    assert_eq!(status, 201, "publish failed: {body}");
}

fn preview(server: &TestServer, token: &str, channel_id: &str, action: &str) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/preview"),
        &json!({"action": action}),
        Some(token),
    )
}

fn archive(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    operation_id: &str,
    ticket_id: &str,
    confirm: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/archive"),
        &json!({
            "operation_id": operation_id,
            "ticket_id": ticket_id,
            "confirm": confirm,
        }),
        Some(token),
    )
}

fn archive_channel(server: &TestServer, token: &str, channel_id: &str) -> Value {
    let (status, body) = preview(server, token, channel_id, "archive");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let confirm = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, archived) = archive(
        server,
        token,
        channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &ticket,
        &confirm,
    );
    assert_eq!(status, 200, "{archived}");
    archived
}

fn purge(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    ticket_id: &str,
    confirm: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/purge"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": ticket_id,
            "confirm": confirm,
        }),
        Some(token),
    )
}

fn restore(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    ticket_id: &str,
    confirm: &str,
) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/restore"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": ticket_id,
            "confirm": confirm,
        }),
        Some(token),
    )
}

fn job_status(server: &TestServer, token: &str, job_id: &str) -> (u16, Value) {
    get(
        server.address,
        &format!("/v1/admin/jobs/{job_id}"),
        Some(token),
    )
}

fn wait_for_phase(
    server: &TestServer,
    token: &str,
    job_id: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, body) = job_status(server, token, job_id);
        assert_eq!(status, 200, "{body}");
        if predicate(&body) {
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {job_id}: {body}"
        );
        sleep(Duration::from_millis(50));
    }
}

fn stop_edit_deadline(server: TestServer, channel_id: &str) -> TestServer {
    let (_, _, directory) = server.stop_keep_directory();
    let database = directory.path().join("server.sqlite3");
    {
        let connection = support::server::open_db(&database);
        connection
            .execute(
                "UPDATE channel_lifecycle
                 SET archived_at = '2026-01-01T00:00:00Z',
                     restore_deadline = '2026-01-02T00:00:00Z'
                 WHERE channel_id = ?1",
                rusqlite::params![channel_id],
            )
            .expect("move the deadline into the past");
    }
    let config = directory.path().join("server.toml");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn backup_create(config: &Path, output: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "backup",
            "create",
            "--config",
            config.to_str().expect("config path"),
            "--output",
            output.to_str().expect("output path"),
            "--json",
        ])
        .output()
        .expect("run backup create")
}

fn backup_restore(config: &Path, set: &Path, deletions: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "backup",
            "restore",
            "--config",
            config.to_str().expect("config path"),
            "--set",
            set.to_str().expect("set path"),
            "--deletions",
            deletions.to_str().expect("deletions path"),
            "--json",
        ])
        .output()
        .expect("run backup restore")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn created_set(output: &Output) -> PathBuf {
    let envelope = envelope(output);
    assert_eq!(envelope["ok"].as_bool(), Some(true), "{envelope}");
    PathBuf::from(
        envelope["data"]["set"]
            .as_str()
            .expect("set path in the envelope"),
    )
}

fn replacement_host() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let directory = private_tempdir();
    let data_dir = directory.path().join("restored-data");
    let config = directory.path().join("server.toml");
    let seeds = [OrganisationSeed {
        id: ORG,
        name: "Pilot",
        admin: "subject-a",
    }];
    std::fs::write(&config, config_text(&data_dir, "127.0.0.1:0", &seeds))
        .expect("write restored config");
    (directory, config, data_dir)
}

fn write_lease(directory: &Path, id: &str, expires_at: &str) {
    let maintenance = directory.join("maintenance");
    std::fs::create_dir_all(&maintenance).expect("maintenance dir");
    std::fs::write(
        maintenance.join(format!("lease-{id}.json")),
        json!({"expires_at": expires_at}).to_string(),
    )
    .expect("lease");
}

fn remove_lease(directory: &Path, id: &str) {
    let _ = std::fs::remove_file(
        directory
            .join("maintenance")
            .join(format!("lease-{id}.json")),
    );
}

fn tombstone(database: &Path, channel_id: &str) -> Option<(String, i64, String, String)> {
    use rusqlite::OptionalExtension;
    let connection =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("read database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    connection
        .query_row(
            "SELECT outcome, generation, purge_requested_at, purged_at
             FROM channel_tombstones WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .expect("query tombstone")
}

#[test]
fn purge_is_blocked_before_the_deadline_and_completes_with_a_tombstone() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    publish_status(&server, &token, &channel_id, 1, &session);
    let archived = archive_channel(&server, &token, &channel_id);
    assert_eq!(archived["state"].as_str(), Some("archived"));

    // Before the restore deadline the purge preview is refused with the
    // earliest time and no ticket.
    let (status, blocked) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 409, "{blocked}");
    assert_eq!(blocked["error"]["code"].as_str(), Some("purge_blocked"));
    assert_eq!(blocked["reason"].as_str(), Some("retention"));
    assert!(blocked["earliest_purge_at"].as_str().is_some());
    assert!(blocked["ticket_id"].is_null());

    let server = stop_edit_deadline(server, &channel_id);

    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["action"].as_str(), Some("purge"));
    assert_eq!(
        body["phrase"].as_str(),
        Some(format!("PURGE pilot {}", &channel_id[..8]).as_str())
    );
    let impact = &body["impact"];
    assert_eq!(impact["legal_hold"].as_bool(), Some(false));
    assert_eq!(impact["second_approver_required"].as_bool(), Some(false));
    assert_eq!(impact["backup_in_progress"].as_bool(), Some(false));
    assert_eq!(impact["open_streams"].as_i64(), Some(0));
    assert_eq!(
        impact["purge_inventory_estimate"]["message"].as_i64(),
        Some(1)
    );
    assert!(
        impact["purge_inventory_estimate"]["event"]
            .as_i64()
            .unwrap_or(0)
            >= 1
    );
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();

    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    assert_eq!(requested["state"].as_str(), Some("purging"));
    assert_eq!(requested["phase"].as_str(), Some("requested"));
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();

    let completed = wait_for_phase(&server, &token, &job_id, |body| {
        matches!(body["phase"].as_str(), Some("completed") | Some("failed"))
    });
    assert_eq!(
        completed["phase"].as_str(),
        Some("completed"),
        "{completed}"
    );
    assert_eq!(completed["outcome"].as_str(), Some("removed"));
    let report = &completed["report"];
    assert_eq!(report["live_rows"].as_i64(), Some(0));
    assert_eq!(report["staged_bytes"].as_i64(), Some(0));
    assert_eq!(report["payload_files"].as_i64(), Some(0));
    assert!(report["held_backups"]["count"].as_i64().is_some());
    assert!(report["open_file_handles"].as_i64().is_some());
    assert!(report["sqlite_free_pages"].as_i64().is_some());
    assert!(report["wal_bytes"].as_i64().is_some());
    assert!(report["sweep_checkpoint"].is_null() || report["sweep_checkpoint"].is_string());
    assert_eq!(report["snapshots"].as_str(), Some("unknown"));
    assert_eq!(report["off_host_backups"].as_str(), Some("unknown"));
    assert_eq!(
        completed["counts"]["message"]["count"].as_i64(),
        Some(1),
        "{completed}"
    );

    let database = server.database();
    let row = tombstone(&database, &channel_id).expect("tombstone");
    assert_eq!(row.0, "removed");
    assert_eq!(row.1, requested["generation"].as_i64().unwrap());
    assert!(!row.2.is_empty());
    assert!(!row.3.is_empty());

    // The channel row and lifecycle row are gone; the tombstone and job stay.
    let connection = rusqlite::Connection::open_with_flags(
        &database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("read database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    let channels: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM channels WHERE channel_id = ?1",
            rusqlite::params![&channel_id],
            |row| row.get(0),
        )
        .expect("channels");
    assert_eq!(channels, 0);
    let lifecycle: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM channel_lifecycle WHERE channel_id = ?1",
            rusqlite::params![&channel_id],
            |row| row.get(0),
        )
        .expect("lifecycle");
    assert_eq!(lifecycle, 0);
    let jobs: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM purge_jobs WHERE channel_id = ?1",
            rusqlite::params![&channel_id],
            |row| row.get(0),
        )
        .expect("jobs");
    assert_eq!(jobs, 1);

    // No subject, body or filesystem path appears in any durable purge record.
    let mut leaked = Vec::new();
    for (sql, column) in [
        (
            "SELECT action || ' ' || COALESCE(ticket_id, '') || ' ' || detail_json
             FROM lifecycle_audit WHERE channel_id = ?1",
            "audit",
        ),
        (
            "SELECT checkpoint_json || ' ' || report_json || ' ' || COALESCE(outcome, '')
             FROM purge_jobs WHERE channel_id = ?1",
            "job",
        ),
        (
            "SELECT item_kind || ' ' || item_id FROM purge_inventory WHERE channel_id = ?1",
            "inventory",
        ),
        (
            "SELECT outcome || ' ' || audit_ref FROM channel_tombstones WHERE channel_id = ?1",
            "tombstone",
        ),
    ] {
        let mut statement = connection.prepare(sql).expect("prepare");
        let rows: Vec<String> = statement
            .query_map(rusqlite::params![&channel_id], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        for row in rows {
            for marker in ["synthetic content", "synthetic status", "pilot"] {
                if row.contains(marker) {
                    leaked.push((column, marker, row.clone()));
                }
            }
        }
    }
    assert!(
        leaked.is_empty(),
        "content leaked into durable rows: {leaked:?}"
    );

    // Another organisation gets the uniform 404.
    let other = exchange(&server, "subject-e", ORG_TWO);
    let (status, body) = job_status(&server, &access(&other), &job_id);
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("not_found"));
}

#[test]
fn legal_hold_and_second_approver_refuse_the_request_without_writing() {
    let server = start("legal_hold = true\n");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    archive_channel(&server, &token, &channel_id);
    let (status, blocked) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 409, "{blocked}");
    assert_eq!(blocked["reason"].as_str(), Some("legal_hold"));
    assert!(blocked["earliest_purge_at"].is_null());

    // A hold that begins after the preview refuses the request as well.
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (_, _, directory) = server.stop_keep_directory();
    let config = directory.path().join("server.toml");
    let text = std::fs::read_to_string(&config).expect("configuration");
    let held = format!("{text}\n[lifecycle]\nlegal_hold = true\n");
    std::fs::write(&config, held).expect("hold");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    let (status, blocked) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 409, "{blocked}");
    assert_eq!(blocked["reason"].as_str(), Some("legal_hold"));
    assert_eq!(phase_of(&server, &channel_id), "archived");

    let server = start("second_approver = true\n");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, blocked) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 409, "{blocked}");
    assert_eq!(blocked["reason"].as_str(), Some("second_approver"));

    // Whoever asked for it is not the second person.
    let approve = |token: &str| {
        post(
            server.address,
            &format!("/v1/admin/channels/{channel_id}/purge/approve"),
            &json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "ticket_id": ticket,
            }),
            Some(token),
        )
    };
    let approvals = "SELECT count(*) FROM purge_approvals WHERE channel_id = ?1";
    let (status, refused) = approve(&token);
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));
    assert_eq!(count_rows(&server, approvals, &channel_id), 0);
    // Nor would a row of theirs count.
    let database = rusqlite::Connection::open(server.database()).expect("database");
    database
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("wait for the server");
    database
        .execute(
            "INSERT INTO purge_approvals (channel_id, ticket_id, approver_account_id, approved_at)
             SELECT channel_id, ticket_id, actor_account_id, '2026-01-01T00:00:00Z'
             FROM lifecycle_tickets WHERE ticket_id = ?1",
            [&ticket],
        )
        .expect("an approval of their own");
    let (status, blocked) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 409, "{blocked}");
    assert_eq!(blocked["reason"].as_str(), Some("second_approver"));

    // Add a second human administrator and approve the same ticket.
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "admin",
            "kind": "human",
            "name": "subject-b",
        }),
        Some(&token),
    );
    assert_eq!(status, 201, "{body}");
    let approver = exchange(&server, "subject-b", ORG);
    let approver_token = access(&approver);
    let (status, approved) = approve(&approver_token);
    assert_eq!(status, 200, "{approved}");
    assert_eq!(approved["approved"].as_bool(), Some(true));
    // An approver who is no administrator any more does not count either.
    let role = |role: &str| {
        let account = approver["account"]["account_id"].as_str().expect("account");
        let changed = database
            .execute(
                "UPDATE org_memberships SET role = ?1 WHERE account_id = ?2",
                [role, account],
            )
            .expect("role");
        assert_eq!(changed, 1);
    };
    role("member");
    let (status, blocked) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 409, "{blocked}");
    assert_eq!(blocked["reason"].as_str(), Some("second_approver"));
    role("admin");
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id");
    wait_for_phase(&server, &approver_token, job_id, |body| {
        body["phase"].as_str() == Some("completed")
    });
}

/// The ticket and its approval do not outlive the role.
#[test]
fn who_is_no_administrator_any_more_neither_purges_nor_approves() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    set_role(&server, "member");
    let (status, refused) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));
    let (status, refused) = post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/purge/approve"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": uuid::Uuid::new_v4().to_string(),
        }),
        Some(&token),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("forbidden"));
    assert_eq!(phase_of(&server, &channel_id), "archived");
}

#[test]
fn restore_and_purge_cannot_both_win() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    archive_channel(&server, &token, &channel_id);

    // Mint both tickets at the same preview revision on a stopped server, so
    // neither preview invalidates the other. A held backup keeps the purge
    // job in `draining` long enough to observe the loser's conflict.
    let (_, _, directory) = server.stop_keep_directory();
    let database = directory.path().join("server.sqlite3");
    let (generation, revision): (i64, i64) = {
        let connection = support::server::open_db(&database);
        connection
            .execute(
                "UPDATE channel_lifecycle
                 SET archived_at = '2026-01-01T00:00:00Z',
                     restore_deadline = '2026-01-02T00:00:00Z'
                 WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
            )
            .expect("deadline");
        connection
            .query_row(
                "SELECT c.generation, l.preview_revision
                 FROM channels c JOIN channel_lifecycle l ON l.channel_id = c.channel_id
                 WHERE c.channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("generation")
    };
    let purge_ticket = uuid::Uuid::new_v4().to_string();
    let restore_ticket = uuid::Uuid::new_v4().to_string();
    {
        let connection = support::server::open_db(&database);
        for (ticket, action) in [(&purge_ticket, "purge"), (&restore_ticket, "restore")] {
            connection
                .execute(
                    "INSERT INTO lifecycle_tickets
                     (ticket_id, channel_id, actor_account_id, action, generation,
                      preview_revision, created_at, expires_at, consumed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                             '2026-01-01T00:00:00Z', '2030-01-01T00:00:00Z', NULL)",
                    rusqlite::params![
                        ticket,
                        &channel_id,
                        admin["account"]["account_id"].as_str().expect("account"),
                        action,
                        generation,
                        revision
                    ],
                )
                .expect("ticket");
        }
    }
    write_lease(directory.path(), "race", "2030-01-01T00:00:00Z");
    let config = directory.path().join("server.toml");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);

    let phrase_purge = format!("PURGE pilot {}", &channel_id[..8]);
    let phrase_restore = format!("RESTORE pilot {}", &channel_id[..8]);
    // The purge is approved before the race. Otherwise it would always lose.
    let path = format!("/v1/admin/channels/{channel_id}/purge");
    let request = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "ticket_id": purge_ticket,
        "confirm": phrase_purge,
    });
    let purge = || post_once(server.address, &path, &request, Some(&token));
    let (status, asked) = purge();
    assert_eq!(status, 403, "{asked}");
    approve(
        server.address,
        asked["approval_id"].as_str().expect("approval id"),
    );
    let ready = std::sync::Barrier::new(2);
    let (purge_status, restore_status) = std::thread::scope(|scope| {
        let purge = scope.spawn(|| {
            ready.wait();
            purge().0
        });
        let restore = scope.spawn(|| {
            ready.wait();
            restore(
                &server,
                &token,
                &channel_id,
                &restore_ticket,
                &phrase_restore,
            )
            .0
        });
        (
            purge.join().expect("purge"),
            restore.join().expect("restore"),
        )
    });
    assert!(
        (purge_status == 200) ^ (restore_status == 200),
        "exactly one action wins: purge={purge_status} restore={restore_status}"
    );
    let loser = if purge_status == 200 {
        restore_status
    } else {
        purge_status
    };
    assert_eq!(loser, 409, "the loser is refused");
    if purge_status == 200 {
        let (_, body) = preview(&server, &token, &channel_id, "restore");
        assert_eq!(body["error"]["code"].as_str(), Some("lifecycle_conflict"));
        assert_eq!(body["phase"].as_str(), Some("purging"));
    } else {
        let (_, body) = preview(&server, &token, &channel_id, "purge");
        assert_eq!(body["error"]["code"].as_str(), Some("lifecycle_conflict"));
        assert_eq!(body["phase"].as_str(), Some("open"));
    }
}

#[test]
fn purging_refuses_data_and_waits_for_a_held_backup() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    publish_status(&server, &token, &channel_id, 1, &session);
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let directory = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .to_path_buf();
    write_lease(&directory, "held", "2030-01-01T00:00:00Z");

    // A sibling channel's files must never be touched.
    let other = create_channel(&server, &token, "other");
    let other_id = other["channel_id"].as_str().expect("other id").to_owned();
    let sibling = directory.join("files").join(&other_id);
    std::fs::create_dir_all(&sibling).expect("sibling dir");
    std::fs::write(sibling.join("keep.bin"), b"keep").expect("sibling file");

    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["impact"]["backup_in_progress"].as_bool(), Some(true));
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();

    let draining = wait_for_phase(&server, &token, &job_id, |body| {
        body["phase"].as_str() == Some("draining")
            && body["checkpoint"]["waiting_on"].as_str() == Some("backup")
    });
    assert_eq!(
        draining["checkpoint"]["held_backups"].as_i64(),
        Some(1),
        "{draining}"
    );

    // Data routes are refused while the phase is purging.
    let (status, body) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events"),
        Some(&token),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("channel_not_open"));
    let (status, body) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": requested["generation"].as_i64().unwrap(),
            "session_id": session,
            "kind": "status",
            "subject": "synthetic",
            "body": "synthetic",
        }),
        Some(&token),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("channel_not_open"));
    // Restore is refused with the phase, not a stale ticket.
    let (status, body) = restore(
        &server,
        &token,
        &channel_id,
        &uuid::Uuid::new_v4().to_string(),
        &format!("RESTORE pilot {}", &channel_id[..8]),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("lifecycle_conflict"));
    assert_eq!(body["phase"].as_str(), Some("purging"));
    let (status, _) = job_status(&server, &token, &job_id);
    assert_eq!(status, 200);

    remove_lease(&directory, "held");
    let completed = wait_for_phase(&server, &token, &job_id, |body| {
        matches!(body["phase"].as_str(), Some("completed") | Some("failed"))
    });
    assert_eq!(
        completed["phase"].as_str(),
        Some("completed"),
        "{completed}"
    );
    // The released lease is no longer residual at verification time; the
    // drain checkpoint above is where the held backup was reported.
    assert_eq!(
        completed["report"]["held_backups"]["count"].as_i64(),
        Some(0),
        "{completed}"
    );
    assert!(
        completed["report"]["held_backups"]["latest_expiry"].is_null(),
        "{completed}"
    );
    assert!(
        completed["report"]["open_file_handles"].as_i64().is_some(),
        "{completed}"
    );
    assert!(
        sibling.join("keep.bin").exists(),
        "another channel's files must survive"
    );
}

/// Change somebody's role while the server runs: a restart would make its first
/// administrator one again.
fn set_role(server: &TestServer, role: &str) {
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("wait for the server");
    for table in ["org_memberships", "channel_memberships"] {
        connection
            .execute(&format!("UPDATE {table} SET role = ?1"), [role])
            .expect("role");
    }
}

fn restart_with(server: TestServer, edit: impl FnOnce(&rusqlite::Connection)) -> TestServer {
    let (_, _, directory) = server.stop_keep_directory();
    {
        let connection = support::server::open_db(directory.path().join("server.sqlite3"));
        edit(&connection);
    }
    let config = directory.path().join("server.toml");
    let restarted = TestServer::start(&config, directory);
    wait_until_ready(restarted.address);
    restarted
}

fn phase_of(server: &TestServer, channel_id: &str) -> String {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT phase FROM channel_lifecycle WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("phase")
}

fn count_rows(server: &TestServer, sql: &str, channel_id: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(sql, rusqlite::params![channel_id], |row| row.get(0))
        .expect("count")
}

#[test]
fn wrong_expired_and_aged_confirmations_write_nothing() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);

    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();

    // A wrong phrase writes nothing and leaves the ticket unused.
    let (status, refused) = purge(&server, &token, &channel_id, &ticket, "PURGE pilot wrong");
    assert_eq!(status, 400, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("confirmation_required")
    );
    assert_eq!(phase_of(&server, &channel_id), "archived");
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM purge_jobs WHERE channel_id = ?1",
            &channel_id
        ),
        0
    );

    // An expired ticket is durable and checked against the stored clock.
    let expired = ticket.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE lifecycle_tickets SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE ticket_id = ?1",
                rusqlite::params![expired],
            )
            .expect("expire the ticket");
    });
    let (status, refused) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("stale_preview"));
    assert_eq!(refused["reason"].as_str(), Some("expired"));
    assert_eq!(phase_of(&server, &channel_id), "archived");

    // A fresh preview mints a new ticket. Purging still needs an approval.
    let (status, fresh) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{fresh}");
    let ticket = fresh["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = fresh["phrase"].as_str().expect("phrase").to_owned();
    let (status, refused) = post_once(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/purge"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": ticket,
            "confirm": phrase,
        }),
        Some(&token),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("approval_required"));
    assert_eq!(phase_of(&server, &channel_id), "archived");

    // Once approved, the same unconsumed ticket still works once. A
    // held backup keeps the phase `purging` long enough to retry it.
    let directory = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .to_path_buf();
    write_lease(&directory, "reuse", "2030-01-01T00:00:00Z");
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();
    wait_for_phase(&server, &token, &job_id, |body| {
        body["phase"].as_str() == Some("draining")
    });
    let (status, refused) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("lifecycle_conflict")
    );
    assert_eq!(refused["phase"].as_str(), Some("purging"));
    remove_lease(&directory, "reuse");
    wait_for_phase(&server, &token, &job_id, |body| {
        body["phase"].as_str() == Some("completed")
    });
}

/// Only a person may delete a channel for good, as only a person may trim one.
#[test]
fn a_workload_administrator_cannot_purge() {
    let server = start("");
    let token = access(&exchange(&server, "subject-a", ORG));
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({"role": "admin", "kind": "workload", "name": "subject-w"}),
        Some(&token),
    );
    assert_eq!(status, 201, "{body}");
    let workload = access(&exchange(&server, "subject-w", ORG));
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"].as_str().expect("channel").to_owned();
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let phrase = format!("PURGE pilot {}", &channel_id[..8]);
    let ticket = uuid::Uuid::new_v4().to_string();
    for (status, refused) in [
        preview(&server, &workload, &channel_id, "purge"),
        purge(&server, &workload, &channel_id, &ticket, &phrase),
    ] {
        assert_eq!(status, 403, "{refused}");
        let code = refused["error"]["code"].as_str();
        assert_eq!(code, Some("operator_forbidden"));
    }
    let _ = server.stop_gracefully();
}

#[test]
fn authority_and_privacy_are_enforced() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);

    // An agent session is an operator, not a lifecycle administrator.
    let (status, refused) = post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/preview"),
        &json!({"action": "purge", "session_id": uuid::Uuid::new_v4().to_string()}),
        Some(&token),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("operator_forbidden")
    );
    let (status, refused) = post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/purge"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": uuid::Uuid::new_v4().to_string(),
            "confirm": format!("PURGE pilot {}", &channel_id[..8]),
            "session_id": uuid::Uuid::new_v4().to_string(),
        }),
        Some(&token),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("operator_forbidden")
    );
    let (status, refused) = post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/purge/approve"),
        &json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": uuid::Uuid::new_v4().to_string(),
            "session_id": uuid::Uuid::new_v4().to_string(),
        }),
        Some(&token),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("operator_forbidden")
    );

    // A plain member who is not a channel member is a uniform 404.
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "name": "subject-b",
        }),
        Some(&token),
    );
    assert_eq!(status, 201, "{body}");
    let member = exchange(&server, "subject-b", ORG);
    let member_token = access(&member);
    let (status, refused) = preview(&server, &member_token, &channel_id, "purge");
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_found"));

    // A channel administrator who is not an organisation administrator can
    // purge the channel they own.
    let owned = create_channel(&server, &member_token, "member-owned");
    let owned_id = owned["channel_id"].as_str().expect("owned id").to_owned();
    archive_channel(&server, &member_token, &owned_id);
    let server = stop_edit_deadline(server, &owned_id);
    let (status, body) = preview(&server, &member_token, &owned_id, "purge");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["action"].as_str(), Some("purge"));

    // The organisation administrator can purge the pilot channel; another
    // organisation is a uniform 404.
    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let directory = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .to_path_buf();
    write_lease(&directory, "privacy", "2030-01-01T00:00:00Z");
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();
    let (status, refused) = job_status(&server, &member_token, &job_id);
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_found"));

    let other = exchange(&server, "subject-e", ORG_TWO);
    let other_token = access(&other);
    let (status, refused) = preview(&server, &other_token, &channel_id, "purge");
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_found"));
    let (status, refused) = job_status(&server, &other_token, &job_id);
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("not_found"));

    remove_lease(&directory, "privacy");
    wait_for_phase(&server, &token, &job_id, |body| {
        body["phase"].as_str() == Some("completed")
    });
}

#[test]
fn a_restart_resumes_deleting_without_a_second_tombstone() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    publish_status(&server, &token, &channel_id, 1, &session);
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let directory = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .to_path_buf();
    write_lease(&directory, "restart", "2030-01-01T00:00:00Z");

    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();
    wait_for_phase(&server, &token, &job_id, |body| {
        body["phase"].as_str() == Some("draining")
    });

    // A legal hold also stops a purge that was requested before it was set.
    let config = directory.join("server.toml");
    let text = std::fs::read_to_string(&config).expect("configuration");
    let held = format!("{text}\n[lifecycle]\nlegal_hold = true\n");
    std::fs::write(&config, held).expect("hold");
    let server = restart_with(server, |_| {});
    wait_for_phase(&server, &token, &job_id, |body| {
        body["checkpoint"]["waiting_on"].as_str() == Some("legal_hold")
            && body["phase"].as_str() == Some("draining")
    });
    std::fs::write(&config, text).expect("no hold");

    // Stop mid-flight, simulate a partial deletion and resume from `deleting`.
    let channel = channel_id.clone();
    let job = job_id.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "DELETE FROM events WHERE channel_id = ?1",
                rusqlite::params![channel],
            )
            .expect("partial deletion");
        connection
            .execute(
                "UPDATE purge_jobs
                 SET phase = 'deleting',
                     checkpoint_json = '{\"phase\":\"deleting\",\"table\":\"notice_receipts\",\"deleted\":0}',
                     updated_at = '2026-01-01T00:00:01Z'
                 WHERE job_id = ?1",
                rusqlite::params![job],
            )
            .expect("resume checkpoint");
    });
    // A backup that began meanwhile still finds the files.
    let file = directory.join("files").join(&channel_id).join("kept.bin");
    std::fs::create_dir_all(file.parent().expect("folder")).expect("channel folder");
    std::fs::write(&file, b"synthetic").expect("file");
    wait_for_phase(&server, &token, &job_id, |body| {
        body["checkpoint"]["table"].as_str() == Some("files")
            && body["checkpoint"]["waiting_on"].as_str() == Some("backup")
            && body["checkpoint"]["held_backups"].as_i64() == Some(1)
    });
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert!(file.exists(), "a backup is running");
    remove_lease(&directory, "restart");

    let completed = wait_for_phase(&server, &token, &job_id, |body| {
        matches!(body["phase"].as_str(), Some("completed") | Some("failed"))
    });
    assert_eq!(
        completed["phase"].as_str(),
        Some("completed"),
        "{completed}"
    );
    assert_eq!(completed["report"]["live_rows"].as_i64(), Some(0));
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = ?1",
            &channel_id
        ),
        1
    );
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM lifecycle_audit
             WHERE channel_id = ?1 AND action = 'purge_complete'",
            &channel_id
        ),
        1
    );

    // A further restart resumes nothing and never writes the proof again.
    let proof = |server: &TestServer| -> (String, String, i64) {
        support::server::open_db(server.database())
            .query_row(
                "SELECT purged_at, COALESCE(audit_ref, ''),
                        (SELECT COUNT(*) FROM lifecycle_audit a
                         WHERE a.channel_id = t.channel_id AND a.action = 'purge_complete')
                 FROM channel_tombstones t WHERE t.channel_id = ?1",
                [&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("proof")
    };
    let before = proof(&server);
    // Its time is in seconds.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let server = restart_with(server, |_| {});
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert_eq!(proof(&server), before);
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = ?1",
            &channel_id
        ),
        1
    );
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM channels WHERE channel_id = ?1",
            &channel_id
        ),
        0
    );
}

#[cfg(unix)]
#[test]
fn an_unremovable_channel_file_fails_honestly_and_resumes_after_a_restart() {
    use std::os::unix::fs::PermissionsExt;

    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    publish_status(&server, &token, &channel_id, 1, &session);
    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let directory = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .to_path_buf();

    // A channel payload directory the server cannot empty: unlinking inside a
    // directory without write permission fails for an unprivileged server.
    struct UnlockOnDrop(std::path::PathBuf);
    impl Drop for UnlockOnDrop {
        fn drop(&mut self) {
            if self.0.exists() {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    let locked = directory.join("files").join(&channel_id).join("locked");
    std::fs::create_dir_all(&locked).expect("locked directory");
    std::fs::write(locked.join("residual.bin"), b"synthetic residual bytes")
        .expect("residual file");
    let _unlock_guard = UnlockOnDrop(locked.clone());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500))
        .expect("lock the directory");

    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();

    let failed = wait_for_phase(&server, &token, &job_id, |body| {
        body["phase"].as_str() == Some("failed")
    });
    assert_eq!(failed["outcome"].as_str(), Some("failed"), "{failed}");
    assert_eq!(
        failed["error_class"].as_str(),
        Some("file_delete_failed"),
        "{failed}"
    );
    assert!(
        failed["report"]["staged_bytes"].as_i64().unwrap_or(0) > 0,
        "{failed}"
    );
    assert!(
        failed["report"]["payload_files"].as_i64().unwrap_or(0) >= 1,
        "{failed}"
    );
    assert!(
        failed["report"]["live_rows"].is_null(),
        "unobserved rows stay null: {failed}"
    );
    assert_eq!(
        failed["checkpoint"]["phase"].as_str(),
        Some("deleting"),
        "the resume repeats the file step: {failed}"
    );
    assert_eq!(failed["report"]["snapshots"].as_str(), Some("unknown"));
    assert_eq!(
        failed["report"]["off_host_backups"].as_str(),
        Some("unknown")
    );
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = ?1",
            &channel_id
        ),
        0,
        "a failed job writes no tombstone"
    );

    // The worker stops on the failure instead of retrying it every tick.
    let updated_at = failed["updated_at"]
        .as_str()
        .expect("updated_at")
        .to_owned();
    sleep(Duration::from_millis(1500));
    let (status, still) = job_status(&server, &token, &job_id);
    assert_eq!(status, 200, "{still}");
    assert_eq!(still["phase"].as_str(), Some("failed"), "{still}");
    assert_eq!(still["updated_at"].as_str(), Some(updated_at.as_str()));

    // Fix the permission; the restart repeats the file step and completes once.
    let unlock = locked.clone();
    let server = restart_with(server, move |_| {
        std::fs::set_permissions(&unlock, std::fs::Permissions::from_mode(0o700))
            .expect("unlock the directory");
    });
    // Readiness is printed before the resumed job finishes, so the stale
    // `failed` row must not satisfy the wait; only completion does.
    let completed = wait_for_phase(&server, &token, &job_id, |body| {
        body["phase"].as_str() == Some("completed")
    });
    assert_eq!(
        completed["phase"].as_str(),
        Some("completed"),
        "{completed}"
    );
    assert_eq!(completed["report"]["payload_files"].as_i64(), Some(0));
    assert_eq!(completed["report"]["staged_bytes"].as_i64(), Some(0));
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = ?1",
            &channel_id
        ),
        1
    );
    assert!(
        !directory.join("files").join(&channel_id).exists(),
        "the channel directory is gone"
    );
}

/// F-042: the tombstone route is the only proof of a purge. A live channel is
/// answered only to an active channel member (another organisation, a non-member
/// or a revoked membership is the uniform 404); a purged channel answers 200 with
/// `removed` to any active organisation member, because the purge deleted the
/// memberships; an unknown channel is the uniform 404 (S7-R6).
#[test]
fn tombstone_route_proves_purge_and_is_uniform_404_otherwise() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    publish_status(&server, &token, &channel_id, 1, &session);

    // A second active organisation member who is not in the channel sees the
    // uniform 404 for a live channel: the route checks channel membership, like
    // every other channel route.
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "name": "subject-b",
        }),
        Some(&token),
    );
    assert_eq!(status, 201, "{body}");
    let outsider = exchange(&server, "subject-b", ORG);
    let outsider_token = access(&outsider);
    let (status, missing) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/tombstone"),
        Some(&outsider_token),
    );
    assert_eq!(status, 404, "{missing}");
    assert_eq!(missing["error"]["code"].as_str(), Some("not_found"));

    // A live channel: no tombstone, but the route still answers the active
    // channel member with the live generation.
    let (status, present) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/tombstone"),
        Some(&token),
    );
    assert_eq!(status, 200, "{present}");
    assert_eq!(present["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(present["outcome"].as_str(), Some("present"));
    assert!(present["generation"].as_i64().unwrap_or(0) >= 1);
    assert!(present["purged_at"].is_null());

    let archived = archive_channel(&server, &token, &channel_id);
    assert_eq!(archived["state"].as_str(), Some("archived"));
    let server = stop_edit_deadline(server, &channel_id);
    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();
    let completed = wait_for_phase(&server, &token, &job_id, |body| {
        matches!(body["phase"].as_str(), Some("completed") | Some("failed"))
    });
    assert_eq!(
        completed["phase"].as_str(),
        Some("completed"),
        "{completed}"
    );

    let (status, tombstone) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/tombstone"),
        Some(&token),
    );
    assert_eq!(status, 200, "{tombstone}");
    assert_eq!(tombstone["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(tombstone["outcome"].as_str(), Some("removed"));
    assert!(tombstone["generation"].as_i64().unwrap_or(0) >= 1);
    assert!(tombstone["purged_at"].as_str().is_some());
    // The tombstone branch stays organisation-scoped: the purge deleted the
    // memberships that would prove past access, so any active organisation
    // member can read the content-free proof.
    let (status, removed) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/tombstone"),
        Some(&outsider_token),
    );
    assert_eq!(status, 200, "{removed}");
    assert_eq!(removed["outcome"].as_str(), Some("removed"));
    // IDs and timestamps only: no content, name or actor.
    for secret in ["pilot", "synthetic content", "infra", "subject-a"] {
        assert!(
            !tombstone.to_string().contains(secret),
            "the tombstone has no {secret}"
        );
    }

    // Another organisation's active member sees the uniform 404.
    let other = exchange(&server, "subject-e", ORG_TWO);
    let other_token = access(&other);
    let (status, missing) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/tombstone"),
        Some(&other_token),
    );
    assert_eq!(status, 404, "{missing}");
    assert_eq!(missing["error"]["code"].as_str(), Some("not_found"));

    // An unknown channel is the same 404.
    let unknown = uuid::Uuid::new_v4().to_string();
    let (status, missing) = get(
        server.address,
        &format!("/v1/channels/{unknown}/tombstone"),
        Some(&token),
    );
    assert_eq!(status, 404, "{missing}");
    assert_eq!(missing["error"]["code"].as_str(), Some("not_found"));
}

/// F-035 applies an override that creates a three-table FK cycle. The purge
/// must break it before the delete loop and complete `removed` with one
/// tombstone instead of failing with `step_failed` forever (High 1 fix).
#[test]
fn a_purge_breaks_the_override_cycle_and_completes_removed() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let seed = seed_override(&server, &token, &channel_id);
    assert_eq!(
        cycle_counts(&server, &channel_id),
        (1, 1, 1),
        "the applied override sets every cross-reference"
    );
    assert!(!seed.proposal_id.is_empty() && !seed.override_id.is_empty());

    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();

    let completed = wait_for_phase(&server, &token, &job_id, |body| {
        matches!(body["phase"].as_str(), Some("completed") | Some("failed"))
    });
    assert_eq!(
        completed["phase"].as_str(),
        Some("completed"),
        "the override cycle must not deadlock the delete loop: {completed}"
    );
    assert_eq!(
        completed["outcome"].as_str(),
        Some("removed"),
        "{completed}"
    );
    assert_eq!(completed["report"]["live_rows"].as_i64(), Some(0));
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = ?1",
            &channel_id
        ),
        1,
        "exactly one tombstone"
    );
    for table in [
        "override_audit",
        "transfer_proposals",
        "transition_previews",
        "proposal_items",
        "proposal_approvals",
        "channels",
        "channel_lifecycle",
    ] {
        assert_eq!(
            count_rows(
                &server,
                &format!("SELECT COUNT(*) FROM {table} WHERE channel_id = ?1"),
                &channel_id
            ),
            0,
            "{table} has no live row"
        );
    }
}

/// F-042: a pre-purge backup that contains the F-035 override is restored with
/// the independent deletion log. The server applies the record before
/// readiness and serves no channel, override, proposal or preview row.
#[test]
fn a_restored_pre_purge_backup_with_an_override_applies_its_deletion_log() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let token = access(&admin);
    let channel = create_channel(&server, &token, "pilot");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    seed_override(&server, &token, &channel_id);
    assert_eq!(cycle_counts(&server, &channel_id), (1, 1, 1));

    let author = channel["agent_id"].as_str().expect("author");
    let author_session = create_session(&server, &token, &channel_id, author);
    let task = uuid::Uuid::new_v4().to_string();
    let memory_path = format!("/v1/channels/{channel_id}/task-memory");
    let records = json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "session_id": author_session, "generation": 1, "task_id": task,
        "records": [
            {"source_event_id": uuid::Uuid::new_v4().to_string(), "kind": "brief",
             "title": "Synthetic purge brief", "text": "Synthetic memory to remove"},
            {"source_event_id": uuid::Uuid::new_v4().to_string(), "kind": "progress",
             "text": "Synthetic progress to remove"}
        ]
    });
    let (status, published) = post(server.address, &memory_path, &records, Some(&token));
    assert_eq!(status, 200, "{published}");

    let (reviewer_token, reviewer) =
        join(&server, &token, &channel_id, "subject-reviewer", "reviewer");
    let reviewer_session = create_session(&server, &reviewer_token, &channel_id, &reviewer);
    let review_path = format!("/v1/channels/{channel_id}/reviews");
    let request = json!({
        "session_id": author_session, "generation": 1,
        "review": {
            "operation_id": uuid::Uuid::new_v4().to_string(), "reviewer": "reviewer",
            "target": { "repository": "Synthetic repository", "base": "a".repeat(40),
                        "head": "b".repeat(40), "scope": "Verify synthetic change." }
        }
    });
    let (status, review) = post(server.address, &review_path, &request, Some(&token));
    assert_eq!(status, 200, "{review}");
    let finding = json!({
        "session_id": reviewer_session, "generation": 1,
        "mutation": {
            "operation_id": uuid::Uuid::new_v4().to_string(), "review_id": review["review_id"],
            "pass": 1, "pass_id": review["pass_id"],
            "action": {"kind": "finding", "summary": "Synthetic finding to remove"}
        }
    });
    let (status, result) = post(
        server.address,
        &format!("{review_path}/actions"),
        &finding,
        Some(&reviewer_token),
    );
    assert_eq!(status, 200, "{result}");

    let content_tables = [
        ("shared_tasks", 1),
        ("shared_task_events", 2),
        ("shared_task_receipts", 1),
        ("review_threads", 1),
        ("review_passes", 1),
        ("review_findings", 1),
        ("review_events", 2),
        ("review_receipts", 2),
    ];
    let scoped_counts = |database: &Path, seeded: bool| {
        let db = support::server::open_db(database);
        let indexed: i64 = db
            .query_row(
                "SELECT count(*) FROM fleet_audit_text
             JOIN fleet_audit_catalog d ON d.doc_id = fleet_audit_text.rowid
             WHERE fleet_audit_text MATCH 'synthetic' AND d.channel_id = ?1",
                [&channel_id],
                |row| row.get(0),
            )
            .expect("search index rows");
        assert_eq!(indexed, i64::from(seeded));
        for (table, before_purge) in content_tables {
            let count: i64 = db
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE channel_id = ?1"),
                    [&channel_id],
                    |row| row.get(0),
                )
                .expect("purge content count");
            assert_eq!(count, if seeded { before_purge } else { 0 }, "{table}");
        }
    };
    let original_database = server.database();
    scoped_counts(&original_database, true);

    let config = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .join("server.toml");
    let pre_dir = private_tempdir();
    let pre_set = created_set(&backup_create(&config, pre_dir.path()));

    archive_channel(&server, &token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let (status, body) = preview(&server, &token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, requested) = purge(&server, &token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();
    let completed = wait_for_phase(&server, &token, &job_id, |body| {
        matches!(body["phase"].as_str(), Some("completed") | Some("failed"))
    });
    assert_eq!(
        completed["phase"].as_str(),
        Some("completed"),
        "{completed}"
    );

    scoped_counts(&original_database, false);
    let original = support::server::open_db(&original_database);
    for (kind, count) in [
        ("review_thread", 1),
        ("review_pass", 1),
        ("review_finding", 1),
        ("review_event", 2),
        ("review_receipt", 2),
    ] {
        let stored: i64 = original
            .query_row(
                "SELECT count(*) FROM purge_inventory WHERE job_id = ?1 AND item_kind = ?2",
                rusqlite::params![job_id, kind],
                |row| row.get(0),
            )
            .expect("review inventory counts");
        assert_eq!(stored, count, "{kind}");
    }

    let post_dir = private_tempdir();
    let post_set = created_set(&backup_create(&config, post_dir.path()));
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(post_set.join("manifest.json")).expect("manifest"),
    )
    .expect("parse manifest");
    assert_eq!(manifest["deletions_count"].as_u64(), Some(1));

    let (replacement_dir, restored_config, restored_data) = replacement_host();
    let restored = backup_restore(
        &restored_config,
        &pre_set,
        &post_set.join("deletions.jsonl"),
    );
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stdout)
    );
    assert_eq!(envelope(&restored)["data"]["deletions"].as_u64(), Some(1));

    let restored_server = TestServer::start(&restored_config, replacement_dir);
    wait_until_ready(restored_server.address);
    assert_eq!(
        restored_server.readiness["deletions_applied"].as_u64(),
        Some(1),
        "readiness reports the applied deletion: {}",
        restored_server.readiness
    );
    assert_eq!(
        restored_server.readiness["deletions_unverified"].as_bool(),
        Some(false)
    );
    let database = restored_data.join("server.sqlite3");
    scoped_counts(&database, false);
    let restored_token = access(&exchange(&restored_server, "subject-a", ORG));
    let (status, _) = post(
        restored_server.address,
        &memory_path,
        &records,
        Some(&restored_token),
    );
    assert_eq!(
        status, 404,
        "restored purge cannot accept the old shared task"
    );
    let connection = support::server::open_db(&database);
    for table in [
        "channels",
        "channel_lifecycle",
        "override_audit",
        "transfer_proposals",
        "transition_previews",
        "proposal_items",
        "proposal_approvals",
        "events",
        "messages",
    ] {
        let count: i64 = connection
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE channel_id = ?1"),
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(count, 0, "{table} survives the reconciliation");
    }
    let tombstones: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = ?1",
            rusqlite::params![&channel_id],
            |row| row.get(0),
        )
        .expect("tombstone");
    assert_eq!(tombstones, 1);
    assert!(
        !restored_data.join("files").join(&channel_id).exists(),
        "the purged channel's files are gone"
    );
}

/// The recorded requesting administrator keeps `job status` and `channel
/// status` across `revoking` and after completion, while another organisation
/// member still gets the uniform 404 (Medium 2 fix).
#[test]
fn the_recorded_purge_requester_keeps_status_after_revoking() {
    let server = start("");
    let admin = exchange(&server, "subject-a", ORG);
    let admin_token = access(&admin);
    add_member(&server, &admin_token, "subject-b");
    let member = exchange(&server, "subject-b", ORG);
    let member_token = access(&member);

    // A channel admin who is not an organisation admin requests the purge.
    let channel = create_channel(&server, &member_token, "member-owned");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent id").to_owned();
    let session = create_session(&server, &member_token, &channel_id, &agent_id);
    publish_status(&server, &member_token, &channel_id, 1, &session);
    archive_channel(&server, &member_token, &channel_id);
    let server = stop_edit_deadline(server, &channel_id);
    let directory = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .to_path_buf();
    write_lease(&directory, "access", "2030-01-01T00:00:00Z");

    let (status, body) = preview(&server, &member_token, &channel_id, "purge");
    assert_eq!(status, 200, "{body}");
    let ticket = body["ticket_id"].as_str().expect("ticket").to_owned();
    let phrase = body["phrase"].as_str().expect("phrase").to_owned();
    let (status, requested) = purge(&server, &member_token, &channel_id, &ticket, &phrase);
    assert_eq!(status, 200, "{requested}");
    let job_id = requested["job_id"].as_str().expect("job id").to_owned();

    // `revoking` has run once the job reaches `draining`; the requester's
    // channel membership is revoked at that point.
    let draining = wait_for_phase(&server, &member_token, &job_id, |body| {
        body["phase"].as_str() == Some("draining")
            && body["checkpoint"]["waiting_on"].as_str() == Some("backup")
    });
    assert_eq!(draining["phase"].as_str(), Some("draining"));
    let (status, job) = job_status(&server, &member_token, &job_id);
    assert_eq!(status, 200, "the requester keeps the job read: {job}");
    assert_eq!(job["phase"].as_str(), Some("draining"));
    let (status, lifecycle) = get(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/lifecycle"),
        Some(&member_token),
    );
    assert_eq!(
        status, 200,
        "the requester keeps the channel read: {lifecycle}"
    );
    assert_eq!(lifecycle["phase"].as_str(), Some("purging"));

    // Another plain organisation member who is not a channel member gets the
    // uniform 404 for both reads.
    add_member(&server, &admin_token, "subject-c");
    let outsider = exchange(&server, "subject-c", ORG);
    let outsider_token = access(&outsider);
    let (status, refused) = job_status(&server, &outsider_token, &job_id);
    assert_eq!(status, 404, "{refused}");
    let (status, refused) = get(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/lifecycle"),
        Some(&outsider_token),
    );
    assert_eq!(status, 404, "{refused}");

    remove_lease(&directory, "access");
    let completed = wait_for_phase(&server, &member_token, &job_id, |body| {
        matches!(body["phase"].as_str(), Some("completed") | Some("failed"))
    });
    assert_eq!(
        completed["phase"].as_str(),
        Some("completed"),
        "{completed}"
    );
    assert_eq!(completed["outcome"].as_str(), Some("removed"));

    let (status, job) = job_status(&server, &member_token, &job_id);
    assert_eq!(
        status, 200,
        "the requester keeps the terminal job read: {job}"
    );
    assert_eq!(job["outcome"].as_str(), Some("removed"));
    let (status, lifecycle) = get(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/lifecycle"),
        Some(&member_token),
    );
    assert_eq!(
        status, 200,
        "the requester keeps the terminal channel read: {lifecycle}"
    );
    assert_eq!(lifecycle["channel_id"].as_str(), Some(channel_id.as_str()));
    assert_eq!(lifecycle["phase"].as_str(), Some("purged"));
    assert_eq!(
        lifecycle["purge_job"]["outcome"].as_str(),
        Some("removed"),
        "{lifecycle}"
    );
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM channels WHERE channel_id = ?1",
            &channel_id
        ),
        0
    );

    let (status, refused) = job_status(&server, &outsider_token, &job_id);
    assert_eq!(status, 404, "{refused}");
    let (status, refused) = get(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/lifecycle"),
        Some(&outsider_token),
    );
    assert_eq!(status, 404, "{refused}");
}
