//! F-056 cutover and rollback rehearsal acceptance.
//!
//! Every share is synthetic and lives under a disposable temp directory
//! (S10-O1). The commands run through the real `postquay service` binary, so
//! the deferred scan, the journal compare-and-set and the export writer are the
//! production paths. Each test snapshots the share tree before and after every
//! Postquay command and proves nothing was created, locked, renamed or written
//! there (S10-R3).

#![cfg(unix)]

mod support;
use support::agent::scratch;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::agent::{self, ServiceGuard};
use uuid::Uuid;

const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
const ROOT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const ANSWER: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const DELTA: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const LOCAL: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const EVENT: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
const LATE: &str = "12121212-1212-4121-8121-121212121212";
const LATE_AGAIN: &str = "15151515-1515-4151-8151-151515151515";
const ATTACHED: &str = "13131313-1313-4131-8131-131313131313";
const MISSING_SPOOL: &str = "14141414-1414-4141-8141-141414141414";
const PUBLISHED_LOCAL: &str = "19191919-1919-4191-8191-191919191919";
const LIVE_PEER: &str = "20202020-2020-4020-8020-202020202020";
const POST_FREEZE_DELTA: &str = "23232323-2323-4323-8323-232323232323";
const ORPHAN: &str = "24242424-2424-4424-8424-242424242424";
const ORPHAN_REPLY: &str = "26262626-2626-4626-8626-262626262626";
const ABSENT_PARENT: &str = "25252525-2525-4525-8525-252525252525";
const TRIM_QUESTION: &str = "26262626-2626-4626-8626-262626262626";
const TRIM_ANSWER: &str = "27272727-2727-4727-8727-272727272727";
const TRIM_RESOLUTION: &str = "28282828-2828-4828-8828-282828282828";
const TRIM_PENDING: &str = "f901c173-098a-46d6-aed8-1b62ca83f75e";
const MISSING_BYTES: &[u8] = b"synthetic-missing-attachment";
const BODY_MARKER: &str = "SYNTHETIC_CUTOVER_BODY_5f056";
const SUBJECT_MARKER: &str = "SYNTHETIC_CUTOVER_SUBJECT_5f056";

fn hex_sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn manifest_digest(files: &[(String, u64, String)]) -> String {
    let mut hasher = Sha256::new();
    let mut first = true;
    for (offset, (name, size, sha)) in files.iter().enumerate() {
        for field in [
            (offset + 1).to_string(),
            name.clone(),
            size.to_string(),
            sha.clone(),
        ] {
            if !first {
                hasher.update([0]);
            }
            hasher.update(field.as_bytes());
            first = false;
        }
    }
    format!("{:x}", hasher.finalize())
}

fn make_share(root: &Path) {
    fs::create_dir_all(root.join("OWNER")).expect("owner role");
    fs::create_dir_all(root.join("INFRA")).expect("infra role");
    fs::write(
        root.join("channel.json"),
        json!({
            "protocol_version": 1,
            "channel_id": CHANNEL,
            "roles": ["OWNER", "INFRA"],
            "poll_interval_ms": 250,
            "created_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string(),
    )
    .expect("channel");
    fs::write(root.join("PROTOCOL.md"), b"synthetic protocol description").expect("doc");
}

#[allow(clippy::too_many_arguments)]
fn write_peer_message(
    share: &Path,
    role: &str,
    id: &str,
    thread_id: &str,
    parent_id: Option<&str>,
    kind: &str,
    created_at: &str,
    subject: &str,
    body: &[u8],
) {
    let dir = share.join(role).join(id);
    fs::create_dir_all(&dir).expect("message dir");
    fs::write(dir.join("body.txt"), body).expect("body");
    let message = json!({
        "message_id": id,
        "thread_id": thread_id,
        "parent_id": parent_id,
        "sender_role": role,
        "recipient_role": if role == "OWNER" { "INFRA" } else { "OWNER" },
        "kind": kind,
        "subject": subject,
        "requires_response": kind == "question",
        "created_at": created_at,
        "body_file": "body.txt",
    })
    .to_string();
    fs::write(dir.join("message.json"), &message).expect("message");
    let files = vec![
        (
            "message.json".to_owned(),
            message.len() as u64,
            hex_sha(message.as_bytes()),
        ),
        ("body.txt".to_owned(), body.len() as u64, hex_sha(body)),
    ];
    let digest = manifest_digest(&files);
    let manifest = json!({
        "files": files
            .iter()
            .map(|(name, size, sha)| json!({
                "name": name,
                "size_bytes": size,
                "sha256": sha,
            }))
            .collect::<Vec<_>>(),
        "manifest_digest": digest,
    })
    .to_string();
    fs::write(dir.join("manifest.json"), manifest).expect("manifest");
}

fn write_state(share: &Path, role: &str, processed: &[&str]) {
    fs::write(
        share.join(role).join("state.json"),
        json!({
            "processed": processed,
            "updated_at": "2026-01-02T03:10:00.000Z",
        })
        .to_string(),
    )
    .expect("state");
}

fn base_share(share: &Path) {
    make_share(share);
    write_peer_message(
        share,
        "OWNER",
        ROOT,
        ROOT,
        None,
        "question",
        "2026-01-02T03:00:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{ROOT}").as_bytes(),
    );
    write_peer_message(
        share,
        "INFRA",
        ANSWER,
        ROOT,
        Some(ROOT),
        "answer",
        "2026-01-02T03:01:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{ANSWER}").as_bytes(),
    );
    write_state(share, "OWNER", &[ROOT]);
    write_state(share, "INFRA", &[ANSWER]);
}

struct Node {
    home: PathBuf,
    guard: Option<ServiceGuard>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.guard.take();
        agent::cleanup(&self.home);
    }
}

impl Node {
    fn new() -> Self {
        let home = agent::home();
        fs::create_dir_all(&home).expect("state dir");
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("chmod");
        }
        let guard = agent::start(&home);
        agent::wait_ready(&home);
        Self {
            home,
            guard: Some(guard),
        }
    }

    fn restart(&mut self) {
        self.guard.take();
        let guard = agent::start(&self.home);
        agent::wait_ready(&self.home);
        self.guard = Some(guard);
    }
}

fn run_json(node: &Node, args: &[&str]) -> (Value, Option<i32>) {
    let output = agent::run(&node.home, args);
    let value = agent::envelope(&output);
    (value, output.status.code())
}

fn create_channel(node: &Node, name: &str, agent_name: &str) {
    let output = agent::run(
        &node.home,
        &["channel", "create", name, "--agent", agent_name],
    );
    assert!(
        output.status.success(),
        "channel create: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn attach(node: &Node, share: &Path, channel: &str) {
    let (value, code) = run_json(
        node,
        &[
            "legacy",
            "attach",
            "--share",
            share.to_str().expect("share path"),
            "--role",
            "OWNER",
            "--channel",
            channel,
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "attach: {value}");
}

fn import(node: &Node, share: &Path, channel: &str) {
    let (value, code) = run_json(
        node,
        &[
            "legacy",
            "import",
            "--share",
            share.to_str().expect("share path"),
            "--channel",
            channel,
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "import: {value}");
}

fn cutover(node: &Node, action: &str, channel: &str) -> (Value, Option<i32>) {
    run_json(
        node,
        &["legacy", "cutover", action, "--channel", channel, "--json"],
    )
}

fn cutover_export(node: &Node, channel: &str, out: &Path) -> (Value, Option<i32>) {
    run_json(
        node,
        &[
            "legacy",
            "cutover",
            "rollback-export",
            "--channel",
            channel,
            "--out",
            out.to_str().expect("out path"),
            "--json",
        ],
    )
}

fn journal(home: &Path) -> rusqlite::Connection {
    support::server::open_db(home.join("journal.sqlite"))
}

/// A shared channel with the name of a local one, as when a team moves over.
fn add_shared_namesake(connection: &rusqlite::Connection, name: &str) {
    connection
        .execute(
            "INSERT INTO profiles
             (profile_id, name, origin, organisation_id, organisation_name, subject,
              account_id, device_id, credential_ref, desired_state, observed_state,
              last_error, created_at, updated_at)
             VALUES ('00000000-0000-4000-8000-0000000000f1', 'ops',
                     'https://comms.example.test',
                     '00000000-0000-4000-8000-000000000001', 'Synthetic', 'subject',
                     '00000000-0000-4000-8000-0000000000a1',
                     '00000000-0000-4000-8000-0000000000d1', NULL, 'signed_out',
                     'signed_out', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("profile");
    connection
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, profile_id, remote_channel_id, created_at, updated_at)
             VALUES ('00000000-0000-4000-8000-0000000000c2', 1, ?1, 'stopped', 'stopped', 0,
                     '00000000-0000-4000-8000-0000000000f1',
                     '00000000-0000-4000-8000-0000000000c1',
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [name],
        )
        .expect("shared channel");
}

fn channel_id(node: &Node, channel: &str) -> String {
    journal(&node.home)
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("channel id")
}

fn agent_id(connection: &rusqlite::Connection, channel_id: &str, name: &str) -> String {
    connection
        .query_row(
            "SELECT agent_id FROM memberships WHERE channel_id = ?1 AND display_name = ?2",
            rusqlite::params![channel_id, name],
            |row| row.get(0),
        )
        .expect("agent")
}

fn attachment_state(home: &Path, channel_id: &str) -> (String, Option<String>) {
    journal(home)
        .query_row(
            "SELECT state, freeze_reason FROM legacy_attachments WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("attachment")
}

fn publish_state(home: &Path, channel_id: &str, message_id: &str) -> String {
    journal(home)
        .query_row(
            "SELECT state FROM legacy_publish WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![channel_id, message_id],
            |row| row.get(0),
        )
        .expect("publish")
}

fn cutover_state(home: &Path, channel_id: &str) -> String {
    journal(home)
        .query_row(
            "SELECT state FROM legacy_cutovers WHERE channel_id = ?1
             ORDER BY updated_at DESC LIMIT 1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("cutover")
}

fn channel_desired(home: &Path, channel_id: &str) -> String {
    journal(home)
        .query_row(
            "SELECT desired_state FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("desired state")
}

fn start_channel(node: &Node, channel: &str) -> (Value, Option<i32>) {
    run_json(node, &["channel", "start", channel])
}

/// Poll a condition until it holds or the bounded wait expires. Every test
/// daemon is stopped by its `ServiceGuard` on drop.
fn wait_for(what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if predicate() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(25));
    }
}

fn attachment_value(node: &Node, channel: &str) -> Value {
    let (value, code) = run_json(node, &["legacy", "status", "--channel", channel, "--json"]);
    assert_eq!(code, Some(0), "{value}");
    value["data"]["attachments"][0].clone()
}

fn ingest_count(home: &Path, channel_id: &str) -> i64 {
    journal(home)
        .query_row(
            "SELECT count(*) FROM legacy_ingest WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("ingest count")
}

/// Insert one local message and its pending legacy publication directly in the
/// journal while the daemon is stopped, as a local send would commit them. The
/// adapter publishes it through the real temp-directory-plus-rename path.
fn seed_pending_publish(home: &Path, channel: &str, message_id: &str) {
    let connection = journal(home);
    let channel_id: String = connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("channel id");
    let owner = agent_id(&connection, &channel_id, "owner");
    let infra = agent_id(&connection, &channel_id, "infra");
    let now = "2026-01-02T03:02:00.000Z";
    connection
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body,
              actor_agent_name, created_at)
             VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, ?5, ?6, 'owner', ?7)",
            rusqlite::params![
                channel_id,
                message_id,
                owner,
                infra,
                SUBJECT_MARKER,
                format!("{BODY_MARKER}-{message_id}"),
                now,
            ],
        )
        .expect("local message");
    connection
        .execute(
            "INSERT INTO legacy_publish
             (channel_id, message_id, state, attempts, last_error, created_at, updated_at)
             VALUES (?1, ?2, 'pending', 0, NULL, ?3, ?3)",
            rusqlite::params![channel_id, message_id, now],
        )
        .expect("publish");
}

/// Seed one resolved thread with published events and a pending publication on
/// its question, so a local preview is non-empty and the pending-publication
/// guard is reached (S7-R11/S8-R11).
fn seed_resolved_thread_with_pending(home: &Path, channel: &str) {
    let connection = journal(home);
    let channel_id: String = connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("channel id");
    let owner = agent_id(&connection, &channel_id, "owner");
    let infra = agent_id(&connection, &channel_id, "infra");
    let now = "2026-01-02T03:00:00.000Z";
    let rows = [
        (1i64, TRIM_QUESTION, "question", None, 1i64, owner.as_str()),
        (
            2,
            TRIM_ANSWER,
            "answer",
            Some(TRIM_QUESTION),
            0,
            infra.as_str(),
        ),
        (
            3,
            TRIM_RESOLUTION,
            "resolution",
            Some(TRIM_QUESTION),
            0,
            owner.as_str(),
        ),
        (4, TRIM_PENDING, "question", None, 1, owner.as_str()),
    ];
    for (sequence, message_id, kind, parent, requires_response, sender) in rows {
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                rusqlite::params![
                    channel_id,
                    sequence,
                    Uuid::new_v4().to_string(),
                    sender,
                    now,
                    json!({"message_id": message_id}).to_string(),
                ],
            )
            .expect("event");
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body,
                  actor_agent_name, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'owner', ?11)",
                rusqlite::params![
                    channel_id,
                    message_id,
                    parent.unwrap_or(message_id),
                    parent,
                    sender,
                    if kind == "question" {
                        Some(infra.as_str())
                    } else {
                        Some(owner.as_str())
                    },
                    kind,
                    requires_response,
                    SUBJECT_MARKER,
                    format!("{BODY_MARKER}-{message_id}"),
                    now,
                ],
            )
            .expect("message");
        // The share holds the whole resolved thread, and not the last question.
        let state = if message_id == TRIM_PENDING {
            "pending"
        } else {
            "published"
        };
        connection
            .execute(
                "INSERT INTO legacy_publish
                 (channel_id, message_id, state, attempts, last_error, created_at, updated_at,
                  share_channel_id)
                 VALUES (?1, ?2, ?3, 0, NULL, ?4, ?4,
                         (SELECT legacy_channel_id FROM legacy_attachments
                          WHERE channel_id = ?1))",
                rusqlite::params![channel_id, message_id, state, now],
            )
            .expect("publish");
    }
}

/// Every entry, size, mode and modification time under the share root. Reading
/// a directory never changes its mtime, so a stable snapshot proves the command
/// did not create, lock, rename or write anything in the source share.
fn snapshot(root: &Path) -> Vec<(String, u64, u32, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    fn walk(root: &Path, path: &Path, out: &mut Vec<(String, u64, u32, i64, i64)>) {
        let mut entries: Vec<_> = fs::read_dir(path)
            .expect("read dir")
            .map(|entry| entry.expect("entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let metadata = fs::symlink_metadata(entry.path()).expect("metadata");
            let relative = entry
                .path()
                .strip_prefix(root)
                .expect("relative")
                .to_string_lossy()
                .into_owned();
            out.push((
                relative,
                metadata.len(),
                metadata.mode(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            ));
            if metadata.is_dir() {
                walk(root, &entry.path(), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

fn assert_share_unchanged(share: &Path, before: &[(String, u64, u32, i64, i64)], what: &str) {
    assert_eq!(
        snapshot(share),
        before,
        "{what} must not create, lock, rename or write anything in the source share"
    );
}

/// Insert one local message with a pending legacy publication and one
/// unrepresentable event directly in the journal, as if another local command
/// had committed them while the daemon was stopped (S7-R11/S8-R11).
fn seed_local_work(home: &Path, channel: &str) {
    let connection = journal(home);
    let channel_id: String = connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("channel id");
    let owner = agent_id(&connection, &channel_id, "owner");
    let infra = agent_id(&connection, &channel_id, "infra");
    let now = "2026-01-02T04:00:00.000Z";
    connection
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body,
              actor_agent_name, created_at)
             VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, ?5, ?6, 'owner', ?7)",
            rusqlite::params![
                channel_id,
                LOCAL,
                owner,
                infra,
                SUBJECT_MARKER,
                format!("{BODY_MARKER}-{LOCAL}"),
                now,
            ],
        )
        .expect("local message");
    connection
        .execute(
            "INSERT INTO legacy_publish
             (channel_id, message_id, state, attempts, last_error, created_at, updated_at)
             VALUES (?1, ?2, 'pending', 0, NULL, ?3, ?3)",
            rusqlite::params![channel_id, LOCAL, now],
        )
        .expect("publish");
    let generation: i64 = connection
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("generation");
    let sequence: i64 = connection
        .query_row(
            "SELECT coalesce(max(sequence), 0) + 1 FROM events WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("sequence");
    connection
        .execute(
            "INSERT INTO events
             (channel_id, sequence, event_id, kind, actor_agent_id, generation,
              created_at, payload)
             VALUES (?1, ?2, ?3, 'work_transferred', NULL, ?4,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), '{}')",
            rusqlite::params![channel_id, sequence, EVENT, generation],
        )
        .expect("event");
}

/// Insert one post-cutover local message whose attachment row points at a
/// spool ID with no file, as if the spool file were lost before a rollback
/// export (S7-R11/S8-R11). The export stops the channel, then fails its copy.
fn seed_local_missing_attachment(home: &Path, channel: &str) {
    let connection = journal(home);
    let channel_id: String = connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("channel id");
    let owner = agent_id(&connection, &channel_id, "owner");
    let infra = agent_id(&connection, &channel_id, "infra");
    let now = "2026-01-02T04:10:00.000Z";
    connection
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body,
              actor_agent_name, created_at)
             VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, ?5, ?6, 'owner', ?7)",
            rusqlite::params![
                channel_id,
                ATTACHED,
                owner,
                infra,
                SUBJECT_MARKER,
                format!("{BODY_MARKER}-{ATTACHED}"),
                now,
            ],
        )
        .expect("local message");
    connection
        .execute(
            "INSERT INTO spool_files
             (spool_id, channel_id, profile_id, name, size_bytes, sha256, state,
              created_at, staged_at)
             VALUES (?1, ?2, NULL, 'missing.bin', ?3, ?4, 'staged', ?5, ?5)",
            rusqlite::params![
                MISSING_SPOOL,
                channel_id,
                MISSING_BYTES.len() as i64,
                hex_sha(MISSING_BYTES),
                now,
            ],
        )
        .expect("spool row");
    connection
        .execute(
            "INSERT INTO message_attachments
             (channel_id, message_id, attachment_index, origin, name, size_bytes,
              sha256, spool_id, blob_id, cache_path, verification_state, error,
              verified_at, created_at)
             VALUES (?1, ?2, 1, 'local', 'missing.bin', ?3, ?4, ?5, NULL, NULL,
                     'verified', NULL, ?6, ?6)",
            rusqlite::params![
                channel_id,
                ATTACHED,
                MISSING_BYTES.len() as i64,
                hex_sha(MISSING_BYTES),
                MISSING_SPOOL,
                now,
            ],
        )
        .expect("attachment");
}

fn verify_bundle_manifests(bundle: &Path) {
    for role in ["OWNER", "INFRA"] {
        let role_dir = bundle.join(role);
        assert!(role_dir.is_dir(), "{role} directory");
        assert!(role_dir.join("state.json").is_file());
        let mut entries: Vec<_> = fs::read_dir(&role_dir)
            .expect("role dir")
            .map(|entry| entry.expect("entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if !entry.path().is_dir() {
                continue;
            }
            let dir = entry.path();
            let manifest: Value =
                serde_json::from_slice(&fs::read(dir.join("manifest.json")).expect("manifest"))
                    .expect("parse manifest");
            let files = manifest["files"].as_array().expect("files");
            let mut records: Vec<(String, u64, String)> = Vec::new();
            for file in files {
                let name = file["name"].as_str().expect("name");
                let bytes = fs::read(dir.join(name)).expect("file");
                assert_eq!(
                    bytes.len() as u64,
                    file["size_bytes"].as_u64().expect("size")
                );
                assert_eq!(hex_sha(&bytes), file["sha256"].as_str().expect("sha"));
                records.push((name.to_owned(), bytes.len() as u64, hex_sha(&bytes)));
            }
            assert_eq!(
                manifest_digest(&records),
                manifest["manifest_digest"].as_str().expect("digest")
            );
        }
    }
}

#[test]
fn state_machine_parity_rollback_and_read_only_share() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let mut node = Node::new();
    create_channel(&node, "cutover", "owner");
    attach(&node, &share, "cutover");
    import(&node, &share, "cutover");
    let channel = channel_id(&node, "cutover");

    // plan is read-only and idempotent.
    let before = snapshot(&share);
    let (planned, code) = cutover(&node, "plan", "cutover");
    assert_eq!(code, Some(0), "{planned}");
    let data = &planned["data"];
    assert_eq!(data["state"].as_str(), Some("planned"));
    assert_eq!(data["plan"]["messages"].as_i64(), Some(2));
    assert_eq!(
        data["plan"]["ordered_digest"].as_str().map(str::len),
        Some(64)
    );
    let cutover_id = data["cutover_id"].as_str().expect("cutover id").to_owned();
    assert_eq!(cutover_id.len(), 36);
    assert_share_unchanged(&share, &before, "plan");
    let (again, code) = cutover(&node, "plan", "cutover");
    assert_eq!(code, Some(0), "{again}");
    assert_eq!(
        again["data"]["cutover_id"].as_str(),
        Some(cutover_id.as_str())
    );
    assert_share_unchanged(&share, &before, "a repeated plan");

    // Seed a local message and an unrepresentable event while the daemon is
    // stopped; the pending publication must be held at freeze.
    node.guard.take();
    seed_local_work(&node.home, "cutover");
    // One of the share's messages arrived while the channel was attached
    // rather than with the import. The export must know that one as well.
    let connection = journal(&node.home);
    let moved = connection
        .execute(
            "INSERT INTO legacy_ingest
             (channel_id, legacy_message_id, message_id, sender_role, manifest_digest,
              ingested_at)
             SELECT channel_id, legacy_message_id, legacy_message_id, sender_role, manifest_digest,
                    '2026-01-02T03:59:00.000Z'
             FROM legacy_import_messages WHERE legacy_message_id = ?1",
            rusqlite::params![ANSWER],
        )
        .expect("live message");
    assert_eq!(moved, 1);
    connection
        .execute(
            "DELETE FROM legacy_import_messages WHERE legacy_message_id = ?1",
            rusqlite::params![ANSWER],
        )
        .expect("not imported");
    drop(connection);
    node.restart();

    // freeze stops the writer, holds publications and records the watermark.
    let before = snapshot(&share);
    let (frozen, code) = cutover(&node, "freeze", "cutover");
    assert_eq!(code, Some(0), "{frozen}");
    assert_eq!(frozen["data"]["state"].as_str(), Some("frozen"));
    assert_eq!(frozen["data"]["freeze"]["messages"].as_i64(), Some(2));
    assert_eq!(cutover_state(&node.home, &channel), "frozen");
    assert_eq!(
        attachment_state(&node.home, &channel),
        ("frozen".into(), Some("cutover".into()))
    );
    assert_eq!(publish_state(&node.home, &channel, LOCAL), "held");
    assert_share_unchanged(&share, &before, "freeze");

    // A legacy-side delta lands before import-delta; the held publication is
    // allowed because freeze already stopped the writer.
    write_peer_message(
        &share,
        "INFRA",
        DELTA,
        ROOT,
        Some(ANSWER),
        "clarification",
        "2026-01-02T03:05:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{DELTA}").as_bytes(),
    );
    write_state(&share, "INFRA", &[ANSWER, DELTA]);
    let before = snapshot(&share);
    let (imported, code) = cutover(&node, "import-delta", "cutover");
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(1));
    assert_eq!(imported["data"]["complete"].as_bool(), Some(true));
    assert_eq!(imported["data"]["has_more"].as_bool(), Some(false));
    assert_eq!(cutover_state(&node.home, &channel), "delta_imported");
    assert_eq!(publish_state(&node.home, &channel, LOCAL), "held");
    assert_share_unchanged(&share, &before, "import-delta");

    // The service runs no import now, so one that says so could not write its end.
    let changed = journal(&node.home)
        .execute(
            "UPDATE legacy_import_batches SET state = 'running' WHERE rowid = (
                 SELECT max(rowid) FROM legacy_import_batches WHERE channel_id = ?1)",
            [&channel],
        )
        .expect("batch");
    assert_eq!(changed, 1);

    // parity compares content-free fields only and CASes to parity_ok.
    let before = snapshot(&share);
    let (parity, code) = cutover(&node, "parity", "cutover");
    assert_eq!(code, Some(0), "{parity}");
    assert_eq!(parity["data"]["equal"].as_bool(), Some(true));
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");
    let text = serde_json::to_string(&parity).expect("json");
    assert!(!text.contains(BODY_MARKER), "{text}");
    assert!(!text.contains(SUBJECT_MARKER), "{text}");
    assert_share_unchanged(&share, &before, "parity");

    // activate retires the attachment and leaves the channel stopped.
    let before = snapshot(&share);
    let (active, code) = cutover(&node, "activate", "cutover");
    assert_eq!(code, Some(0), "{active}");
    assert_eq!(active["data"]["state"].as_str(), Some("active"));
    assert_eq!(cutover_state(&node.home, &channel), "active");
    assert_eq!(
        attachment_state(&node.home, &channel),
        ("retired".into(), None)
    );
    assert_eq!(publish_state(&node.home, &channel, LOCAL), "held");
    assert_share_unchanged(&share, &before, "activate");

    // A rollback bundle is written outside the share, manifests verify and the
    // local message is representable; the event is quarantined content-free.
    let bundle = root.join("bundle");
    let before = snapshot(&share);
    let (rolled, code) = cutover_export(&node, "cutover", &bundle);
    assert_eq!(code, Some(0), "{rolled}");
    assert_eq!(rolled["data"]["state"].as_str(), Some("rolled_back"));
    assert_eq!(
        rolled["data"]["rollback"]["report"]["messages"].as_i64(),
        Some(1)
    );
    assert_eq!(
        rolled["data"]["rollback"]["report"]["quarantine"].as_i64(),
        Some(1)
    );
    assert_eq!(cutover_state(&node.home, &channel), "rolled_back");
    assert_eq!(
        attachment_state(&node.home, &channel),
        ("idle".into(), None)
    );
    assert_eq!(publish_state(&node.home, &channel, LOCAL), "pending");
    assert_share_unchanged(&share, &before, "rollback-export");
    assert!(bundle.join("channel.json").is_file());
    assert!(bundle.join("quarantine.json").is_file());
    assert!(
        bundle
            .join("OWNER")
            .join(LOCAL)
            .join("manifest.json")
            .is_file()
    );
    verify_bundle_manifests(&bundle);
    let quarantine: Value =
        serde_json::from_slice(&fs::read(bundle.join("quarantine.json")).expect("quarantine"))
            .expect("parse quarantine");
    let items = quarantine["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["item_id"].as_str(), Some(EVENT));
    assert_eq!(items[0]["item_kind"].as_str(), Some("event"));
    assert_eq!(items[0]["reason"].as_str(), Some("unrepresentable_event"));
    let quarantine_text = quarantine.to_string();
    assert!(!quarantine_text.contains(BODY_MARKER), "{quarantine_text}");
    assert!(
        !quarantine_text.contains(SUBJECT_MARKER),
        "{quarantine_text}"
    );

    // status is a content-free read after the rollback.
    let (status, code) = cutover(&node, "status", "cutover");
    assert_eq!(code, Some(0), "{status}");
    assert_eq!(
        status["data"]["cutover"]["state"].as_str(),
        Some("rolled_back")
    );
    assert_eq!(status["data"]["attachment"]["state"].as_str(), Some("idle"));
    let status_text = serde_json::to_string(&status).expect("json");
    assert!(!status_text.contains(BODY_MARKER), "{status_text}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn parity_mismatch_crash_resume_detach_and_export_refusals() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let mut node = Node::new();
    create_channel(&node, "resume", "owner");
    attach(&node, &share, "resume");
    import(&node, &share, "resume");
    let channel = channel_id(&node, "resume");

    // activate is refused before parity.
    let (refused, code) = cutover(&node, "activate", "resume");
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("legacy_conflict"));
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("state")
    );

    let (planned, code) = cutover(&node, "plan", "resume");
    assert_eq!(code, Some(0), "{planned}");
    let (frozen, code) = cutover(&node, "freeze", "resume");
    assert_eq!(code, Some(0), "{frozen}");

    // Simulate a crash between freeze and activation: stop and restart the
    // daemon. The persisted state and the frozen writer survive; the next
    // command continues and no command is replayed implicitly.
    node.restart();
    assert_eq!(cutover_state(&node.home, &channel), "frozen");
    assert_eq!(
        attachment_state(&node.home, &channel),
        ("frozen".into(), Some("cutover".into()))
    );
    let (status, code) = cutover(&node, "status", "resume");
    assert_eq!(code, Some(0), "{status}");
    assert_eq!(status["data"]["cutover"]["state"].as_str(), Some("frozen"));

    // Import a clean delta, then change the share without importing it: parity
    // must fail with exit 8 and leave the state at delta_imported.
    write_peer_message(
        &share,
        "INFRA",
        DELTA,
        ROOT,
        Some(ANSWER),
        "clarification",
        "2026-01-02T03:05:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{DELTA}").as_bytes(),
    );
    write_state(&share, "INFRA", &[ANSWER, DELTA]);
    let (imported, code) = cutover(&node, "import-delta", "resume");
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(cutover_state(&node.home, &channel), "delta_imported");
    write_peer_message(
        &share,
        "OWNER",
        "ffffffff-ffff-4fff-8fff-ffffffffffff",
        ROOT,
        Some(DELTA),
        "ack",
        "2026-01-02T03:06:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-ffff").as_bytes(),
    );
    let before = snapshot(&share);
    let (mismatch, code) = cutover(&node, "parity", "resume");
    assert_eq!(code, Some(8), "{mismatch}");
    assert_eq!(
        mismatch["error"]["code"].as_str(),
        Some("legacy_parity_failed")
    );
    let fields = mismatch["error"]["details"]["fields"]
        .as_array()
        .expect("fields");
    assert!(
        fields.iter().any(|field| field == "counts"),
        "a missing import is a count mismatch: {fields:?}"
    );
    let mismatch_text = serde_json::to_string(&mismatch).expect("json");
    assert!(!mismatch_text.contains(BODY_MARKER), "{mismatch_text}");
    assert_eq!(cutover_state(&node.home, &channel), "delta_imported");
    assert_share_unchanged(&share, &before, "a failed parity");

    // Export refusals: a non-empty target and a target inside the share.
    let bundle = root.join("bundle");
    fs::create_dir_all(&bundle).expect("bundle");
    fs::write(bundle.join("keep.txt"), b"x").expect("keep");
    let (refused, code) = cutover_export(&node, "resume", &bundle);
    assert_eq!(code, Some(2), "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("legacy_export_failed")
    );
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("not_empty")
    );
    let inside = share.join("bundle");
    let (refused, code) = cutover_export(&node, "resume", &inside);
    assert_eq!(code, Some(2), "{refused}");
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("inside_share")
    );
    assert_eq!(cutover_state(&node.home, &channel), "delta_imported");
    assert_share_unchanged(&share, &before, "a refused export");

    // Detach abandons the non-terminal cutover without an export.
    let (detached, code) = run_json(
        &node,
        &["legacy", "detach", "--channel", "resume", "--json"],
    );
    assert_eq!(code, Some(0), "{detached}");
    assert_eq!(cutover_state(&node.home, &channel), "rolled_back");
    let reason: Option<String> = journal(&node.home)
        .query_row(
            "SELECT rollback_reason FROM legacy_cutovers WHERE channel_id = ?1
             ORDER BY updated_at DESC LIMIT 1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("reason");
    assert_eq!(reason.as_deref(), Some("detached_after_activation"));

    // A second channel can plan and be abandoned before freeze.
    create_channel(&node, "planned", "owner");
    attach(&node, &share, "planned");
    let planned_channel = channel_id(&node, "planned");
    let (planned, code) = cutover(&node, "plan", "planned");
    assert_eq!(code, Some(0), "{planned}");
    // A plan stops nothing, also not after a restart. An earlier version did.
    let running = |node: &Node| {
        wait_for("running adapter", || {
            attachment_state(&node.home, &planned_channel) == ("running".to_owned(), None)
        });
    };
    let (started, code) = start_channel(&node, "planned");
    assert_eq!(code, Some(0), "{started}");
    running(&node);
    node.guard.take();
    journal(&node.home)
        .execute(
            "UPDATE legacy_attachments SET state = 'frozen', freeze_reason = 'cutover'
             WHERE channel_id = ?1",
            rusqlite::params![planned_channel],
        )
        .expect("as an earlier version left it");
    node.restart();
    running(&node);
    node.restart();
    running(&node);
    assert_eq!(cutover_state(&node.home, &planned_channel), "planned");
    let (detached, code) = run_json(
        &node,
        &["legacy", "detach", "--channel", "planned", "--json"],
    );
    assert_eq!(code, Some(0), "{detached}");
    let reason: Option<String> = journal(&node.home)
        .query_row(
            "SELECT rollback_reason FROM legacy_cutovers WHERE channel_id = ?1
             ORDER BY updated_at DESC LIMIT 1",
            rusqlite::params![planned_channel],
            |row| row.get(0),
        )
        .expect("reason");
    assert_eq!(reason.as_deref(), Some("detached_before_freeze"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn activate_rechecks_the_share_and_the_peer_lock() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let node = Node::new();
    create_channel(&node, "activate", "owner");
    attach(&node, &share, "activate");
    import(&node, &share, "activate");
    let channel = channel_id(&node, "activate");
    add_shared_namesake(&journal(&node.home), "activate");
    for action in ["plan", "freeze", "import-delta", "parity"] {
        let (value, code) = cutover(&node, action, "activate");
        assert_eq!(code, Some(0), "{action}: {value}");
    }
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");

    // Freeze stops only this device's writer, so a late peer write after parity
    // must refuse activation instead of being silently lost.
    write_peer_message(
        &share,
        "INFRA",
        LATE,
        ROOT,
        Some(ANSWER),
        "clarification",
        "2026-01-02T03:07:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{LATE}").as_bytes(),
    );
    write_state(&share, "INFRA", &[ANSWER, LATE]);
    let before = snapshot(&share);
    let (refused, code) = cutover(&node, "activate", "activate");
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("legacy_conflict"));
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("share_changed")
    );
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");
    assert_share_unchanged(&share, &before, "a refused activation");
    let refused_text = serde_json::to_string(&refused).expect("json");
    assert!(!refused_text.contains(BODY_MARKER), "{refused_text}");
    assert!(!refused_text.contains(SUBJECT_MARKER), "{refused_text}");

    // The persisted parity_ok state lets the operator import the delta and run
    // parity again, then activate. A step that cannot be written is told, with
    // and without a new message, and is taken once it can be.
    let connection = journal(&node.home);
    connection
        .busy_timeout(Duration::from_secs(10))
        .expect("timeout");
    connection
        .execute_batch(
            "CREATE TRIGGER full BEFORE UPDATE ON legacy_cutovers
             BEGIN SELECT RAISE(ABORT, 'full'); END",
        )
        .expect("trigger");
    for _ in 0..2 {
        let (refused, code) = cutover(&node, "import-delta", "activate");
        assert_ne!(code, Some(0), "{refused}");
        assert_eq!(cutover_state(&node.home, &channel), "parity_ok");
    }
    connection.execute_batch("DROP TRIGGER full").expect("room");
    let (imported, code) = cutover(&node, "import-delta", "activate");
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(0));
    assert_eq!(cutover_state(&node.home, &channel), "delta_imported");
    let (parity, code) = cutover(&node, "parity", "activate");
    assert_eq!(code, Some(0), "{parity}");
    assert_eq!(parity["data"]["equal"].as_bool(), Some(true));
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");

    // A parity re-run that fails while the state stays `parity_ok` must also
    // block activation: the share matches its own scan but not the import.
    write_peer_message(
        &share,
        "INFRA",
        LATE_AGAIN,
        ROOT,
        Some(ANSWER),
        "ack",
        "2026-01-02T03:08:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{LATE_AGAIN}").as_bytes(),
    );
    write_state(&share, "INFRA", &[ANSWER, LATE, LATE_AGAIN]);
    let (mismatch, code) = cutover(&node, "parity", "activate");
    assert_eq!(code, Some(8), "{mismatch}");
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");
    let (refused, code) = cutover(&node, "activate", "activate");
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("share_changed")
    );
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");
    let (imported, code) = cutover(&node, "import-delta", "activate");
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(1));
    let (parity, code) = cutover(&node, "parity", "activate");
    assert_eq!(code, Some(0), "{parity}");
    assert_eq!(parity["data"]["equal"].as_bool(), Some(true));
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");

    // The peer role's `.lock` is the runbook signal that the old poller is
    // still running; activation refuses while it is present.
    let peer_lock = share.join("INFRA").join(".lock");
    fs::write(&peer_lock, b"").expect("peer lock");
    let (refused, code) = cutover(&node, "activate", "activate");
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("peer_writer_active")
    );
    assert!(refused.to_string().contains("delete INFRA/.lock"));
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");
    fs::remove_file(&peer_lock).expect("remove peer lock");

    let before = snapshot(&share);
    let (active, code) = cutover(&node, "activate", "activate");
    assert_eq!(code, Some(0), "{active}");
    assert_eq!(active["data"]["state"].as_str(), Some("active"));
    assert_eq!(cutover_state(&node.home, &channel), "active");
    assert_eq!(
        attachment_state(&node.home, &channel),
        ("retired".into(), None)
    );
    assert_share_unchanged(&share, &before, "activate after a clean re-check");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_refused_export_target_leaves_a_running_channel_running() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let node = Node::new();
    create_channel(&node, "target", "owner");
    attach(&node, &share, "target");
    import(&node, &share, "target");
    let channel = channel_id(&node, "target");
    for action in ["plan", "freeze", "import-delta", "parity", "activate"] {
        let (value, code) = cutover(&node, action, "target");
        assert_eq!(code, Some(0), "{action}: {value}");
    }
    start_channel(&node, "target");
    assert_eq!(channel_desired(&node.home, &channel), "running");

    // A non-empty target is refused before anything is stopped, so an active
    // channel keeps running.
    let bundle = root.join("bundle");
    fs::create_dir_all(&bundle).expect("bundle");
    fs::write(bundle.join("keep.txt"), b"x").expect("keep");
    let before = snapshot(&share);
    let (refused, code) = cutover_export(&node, "target", &bundle);
    assert_eq!(code, Some(2), "{refused}");
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("legacy_export_failed")
    );
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("not_empty")
    );
    assert_eq!(channel_desired(&node.home, &channel), "running");
    assert_eq!(cutover_state(&node.home, &channel), "active");
    assert_eq!(
        attachment_state(&node.home, &channel),
        ("retired".into(), None)
    );
    assert_share_unchanged(&share, &before, "a refused export target");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_write_failure_after_validation_reports_the_stopped_channel() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let mut node = Node::new();
    create_channel(&node, "write", "owner");
    attach(&node, &share, "write");
    import(&node, &share, "write");
    let channel = channel_id(&node, "write");
    for action in ["plan", "freeze", "import-delta", "parity", "activate"] {
        let (value, code) = cutover(&node, action, "write");
        assert_eq!(code, Some(0), "{action}: {value}");
    }
    start_channel(&node, "write");
    assert_eq!(channel_desired(&node.home, &channel), "running");

    // Seed a post-cutover message whose spool file is missing, so the bundle
    // write fails after the target was validated and the channel stopped.
    node.guard.take();
    seed_local_missing_attachment(&node.home, "write");
    node.restart();
    start_channel(&node, "write");
    assert_eq!(channel_desired(&node.home, &channel), "running");

    let bundle = root.join("bundle");
    let before = snapshot(&share);
    let (failed, code) = cutover_export(&node, "write", &bundle);
    assert_eq!(code, Some(2), "{failed}");
    assert_eq!(
        failed["error"]["code"].as_str(),
        Some("legacy_export_failed")
    );
    assert_eq!(
        failed["error"]["details"]["reason"].as_str(),
        Some("write_failed")
    );
    assert_eq!(
        failed["error"]["details"]["channel_stopped"].as_bool(),
        Some(true)
    );
    let failed_text = serde_json::to_string(&failed).expect("json");
    assert!(failed_text.contains("channel start"), "{failed_text}");
    assert!(!failed_text.contains(BODY_MARKER), "{failed_text}");
    assert_eq!(channel_desired(&node.home, &channel), "stopped");
    assert_eq!(cutover_state(&node.home, &channel), "active");
    assert!(bundle.is_dir());
    assert!(
        fs::read_dir(&bundle).expect("bundle").next().is_none(),
        "a failed write leaves no bundle entry"
    );
    assert_share_unchanged(&share, &before, "a failed bundle write");

    let _ = fs::remove_dir_all(&root);
}

/// Before the activation the share stays frozen, a start is refused, and the
/// export can simply be repeated.
#[test]
fn a_write_failure_before_the_activation_asks_for_no_start() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let mut node = Node::new();
    create_channel(&node, "early", "owner");
    attach(&node, &share, "early");
    import(&node, &share, "early");
    let channel = channel_id(&node, "early");
    for action in ["plan", "freeze"] {
        let (value, code) = cutover(&node, action, "early");
        assert_eq!(code, Some(0), "{action}: {value}");
    }
    node.guard.take();
    seed_local_missing_attachment(&node.home, "early");
    node.restart();

    let (failed, code) = cutover_export(&node, "early", &root.join("bundle"));
    assert_eq!(code, Some(2), "{failed}");
    let error = &failed["error"];
    assert_eq!(error["details"]["reason"].as_str(), Some("write_failed"));
    let text = error["message"].as_str().or(error["description"].as_str());
    let text = text.expect("what happened");
    assert!(!text.contains("channel start"), "{text}");
    assert!(text.contains("Run the export again"), "{text}");
    let (refused, _) = start_channel(&node, "early");
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("cutover_frozen")
    );

    fs::write(node.home.join("spool").join(MISSING_SPOOL), MISSING_BYTES)
        .expect("the file is back");
    let (value, code) = cutover_export(&node, "early", &root.join("again"));
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(cutover_state(&node.home, &channel), "rolled_back");

    let _ = fs::remove_dir_all(&root);
}

/// Finding 1 (S10-R8): the documented runbook order imports history first, then
/// attaches and starts the adapter, which live-ingests peer traffic and
/// publishes our own messages. Parity must count both as present through their
/// evidence, and activation must then succeed.
#[test]
fn the_documented_runbook_order_with_live_traffic_reaches_parity() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let mut node = Node::new();
    create_channel(&node, "runbook", "owner");
    attach(&node, &share, "runbook");
    import(&node, &share, "runbook");
    let channel = channel_id(&node, "runbook");

    // Our own local message is committed while the daemon is stopped; the
    // adapter publishes it after start.
    node.guard.take();
    seed_pending_publish(&node.home, "runbook", PUBLISHED_LOCAL);
    node.restart();
    let (started, code) = start_channel(&node, "runbook");
    assert_eq!(code, Some(0), "{started}");

    // The first scan sees the imported answer. It is already present through
    // import provenance, so it must be a duplicate, not a conflict.
    wait_for("the first adapter scan", || {
        attachment_value(&node, "runbook")["last_scan_at"].is_string()
    });
    let attachment = attachment_value(&node, "runbook");
    assert!(
        attachment["last_error"].is_null(),
        "an imported peer message must be a duplicate, not a conflict: {attachment}"
    );
    wait_for("our local publication", || {
        publish_state(&node.home, &channel, PUBLISHED_LOCAL) == "published"
    });
    assert!(
        share
            .join("OWNER")
            .join(PUBLISHED_LOCAL)
            .join("manifest.json")
            .is_file(),
        "the adapter publishes into its own role directory"
    );

    // The peer role ingests our published message: live traffic in the other
    // direction through a second real adapter.
    let peer = Node::new();
    create_channel(&peer, "peer", "owner");
    let (peer_attached, code) = run_json(
        &peer,
        &[
            "legacy",
            "attach",
            "--share",
            share.to_str().expect("share path"),
            "--role",
            "INFRA",
            "--channel",
            "peer",
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{peer_attached}");
    let peer_channel = channel_id(&peer, "peer");
    let (peer_started, code) = start_channel(&peer, "peer");
    assert_eq!(code, Some(0), "{peer_started}");
    wait_for("the peer live ingest", || {
        ingest_count(&peer.home, &peer_channel) >= 2
    });
    let (peer_stopped, code) = run_json(&peer, &["channel", "stop", "peer"]);
    assert_eq!(code, Some(0), "{peer_stopped}");
    // The file stays when its program stops. The operator deletes it after
    // making sure of that.
    fs::remove_file(share.join("INFRA").join(".lock")).expect("left behind");

    // A peer delta lands while our adapter is running: live ingest.
    write_peer_message(
        &share,
        "INFRA",
        LIVE_PEER,
        ROOT,
        Some(ANSWER),
        "clarification",
        "2026-01-02T03:03:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{LIVE_PEER}").as_bytes(),
    );
    write_state(&share, "INFRA", &[ANSWER, LIVE_PEER]);
    wait_for("our live ingest", || {
        ingest_count(&node.home, &channel) >= 1
    });

    let (planned, code) = cutover(&node, "plan", "runbook");
    assert_eq!(code, Some(0), "{planned}");
    assert_eq!(planned["data"]["state"].as_str(), Some("planned"));
    let (frozen, code) = cutover(&node, "freeze", "runbook");
    assert_eq!(code, Some(0), "{frozen}");
    assert_eq!(frozen["data"]["state"].as_str(), Some("frozen"));

    // A legacy-side write after freeze is imported as the delta.
    write_peer_message(
        &share,
        "INFRA",
        POST_FREEZE_DELTA,
        ROOT,
        Some(ANSWER),
        "ack",
        "2026-01-02T03:04:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{POST_FREEZE_DELTA}").as_bytes(),
    );
    write_state(&share, "INFRA", &[ANSWER, LIVE_PEER, POST_FREEZE_DELTA]);
    let (imported, code) = cutover(&node, "import-delta", "runbook");
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(1));
    assert_eq!(imported["data"]["complete"].as_bool(), Some(true));

    let (parity, code) = cutover(&node, "parity", "runbook");
    assert_eq!(code, Some(0), "{parity}");
    assert_eq!(parity["data"]["equal"].as_bool(), Some(true), "{parity}");
    assert_eq!(parity["data"]["share"]["matched"].as_i64(), Some(5));
    assert_eq!(parity["data"]["share"]["unmatched"].as_i64(), Some(0));
    assert_eq!(parity["data"]["import"]["messages"].as_i64(), Some(5));
    assert_eq!(parity["data"]["import"]["trimmed"].as_i64(), Some(0));
    let parity_text = serde_json::to_string(&parity).expect("json");
    assert!(!parity_text.contains(BODY_MARKER), "{parity_text}");

    // What was published from here and trimmed since is still the same message.
    let trimmed = journal(&node.home)
        .execute(
            "UPDATE messages SET subject = '', body = '', manifest_digest = NULL,
                    evicted_at = '2026-01-03T00:00:00Z', eviction_reason = 'local_trim'
             WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![channel, PUBLISHED_LOCAL],
        )
        .expect("trim");
    assert_eq!(trimmed, 1);
    let (parity, code) = cutover(&node, "parity", "runbook");
    assert_eq!(code, Some(0), "{parity}");
    assert_eq!(parity["data"]["equal"].as_bool(), Some(true), "{parity}");
    assert_eq!(parity["data"]["import"]["trimmed"].as_i64(), Some(1));

    let (active, code) = cutover(&node, "activate", "runbook");
    assert_eq!(code, Some(0), "{active}");
    assert_eq!(active["data"]["state"].as_str(), Some("active"));
    assert_eq!(
        attachment_state(&node.home, &channel),
        ("retired".into(), None)
    );

    let _ = fs::remove_dir_all(&root);
}

/// The delta may bring new messages and such a reply together.
#[test]
fn a_delta_with_an_unresolved_reply_goes_on_to_parity() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let node = Node::new();
    create_channel(&node, "mixed", "owner");
    attach(&node, &share, "mixed");
    import(&node, &share, "mixed");
    let channel = channel_id(&node, "mixed");
    for action in ["plan", "freeze"] {
        let (value, code) = cutover(&node, action, "mixed");
        assert_eq!(code, Some(0), "{action}: {value}");
    }
    // One without its parent, and one that answers that.
    for (id, parent) in [
        (DELTA, ANSWER),
        (ORPHAN, ABSENT_PARENT),
        (ORPHAN_REPLY, ORPHAN),
    ] {
        write_peer_message(
            &share,
            "INFRA",
            id,
            ROOT,
            Some(parent),
            "answer",
            "2026-01-02T03:06:00.000Z",
            SUBJECT_MARKER,
            format!("{BODY_MARKER}-{id}").as_bytes(),
        );
    }
    write_state(&share, "INFRA", &[ANSWER, DELTA, ORPHAN, ORPHAN_REPLY]);
    let (imported, code) = cutover(&node, "import-delta", "mixed");
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(1), "{imported}");
    let unresolved = imported["data"]["unresolved"].as_array().map(Vec::len);
    assert_eq!(unresolved, Some(2));
    assert_eq!(cutover_state(&node.home, &channel), "delta_imported");
    let (parity, code) = cutover(&node, "parity", "mixed");
    assert_eq!(code, Some(0), "{parity}");
    let share = &parity["data"]["share"];
    assert_eq!(share["unresolved_replies"].as_i64(), Some(2));
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");
    let _ = fs::remove_dir_all(&root);
}

/// Finding 2 (S10-R9): an unresolved reply never blocks parity by itself but
/// activation refuses until the operator accepts exactly that count; accepted
/// replies are quarantined and appear in a later rollback bundle.
#[test]
fn an_unresolved_reply_needs_explicit_acceptance_and_is_quarantined() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    write_peer_message(
        &share,
        "INFRA",
        ORPHAN,
        ROOT,
        Some(ABSENT_PARENT),
        "answer",
        "2026-01-02T03:06:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{ORPHAN}").as_bytes(),
    );
    write_state(&share, "INFRA", &[ANSWER, ORPHAN]);
    let node = Node::new();
    create_channel(&node, "orphan", "owner");
    attach(&node, &share, "orphan");
    let (imported, code) = run_json(
        &node,
        &[
            "legacy",
            "import",
            "--share",
            share.to_str().expect("share path"),
            "--channel",
            "orphan",
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(2));
    assert_eq!(
        imported["data"]["unresolved"].as_array().map(Vec::len),
        Some(1)
    );
    let channel = channel_id(&node, "orphan");
    for action in ["plan", "freeze", "import-delta"] {
        let (value, code) = cutover(&node, action, "orphan");
        assert_eq!(code, Some(0), "{action}: {value}");
    }
    let (parity, code) = cutover(&node, "parity", "orphan");
    assert_eq!(code, Some(0), "{parity}");
    assert_eq!(parity["data"]["equal"].as_bool(), Some(true));
    assert_eq!(
        parity["data"]["share"]["unresolved_replies"].as_i64(),
        Some(1)
    );
    assert_eq!(parity["data"]["share"]["unmatched"].as_i64(), Some(0));
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");

    // Without the flag and with the wrong count, activation is refused and the
    // state stays at parity_ok.
    let (refused, code) = cutover(&node, "activate", "orphan");
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("legacy_conflict"));
    assert_eq!(
        refused["error"]["details"]["reason"].as_str(),
        Some("unresolved_replies")
    );
    assert_eq!(refused["error"]["details"]["count"].as_i64(), Some(1));
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");
    let (wrong, code) = run_json(
        &node,
        &[
            "legacy",
            "cutover",
            "activate",
            "--channel",
            "orphan",
            "--accept-unresolved",
            "2",
            "--json",
        ],
    );
    assert_eq!(code, Some(6), "{wrong}");
    assert_eq!(
        wrong["error"]["details"]["reason"].as_str(),
        Some("unresolved_replies")
    );
    assert_eq!(cutover_state(&node.home, &channel), "parity_ok");

    // The exact count accepts activation and records the orphan in quarantine.
    let (active, code) = run_json(
        &node,
        &[
            "legacy",
            "cutover",
            "activate",
            "--channel",
            "orphan",
            "--accept-unresolved",
            "1",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{active}");
    assert_eq!(active["data"]["state"].as_str(), Some("active"));
    assert_eq!(
        attachment_state(&node.home, &channel),
        ("retired".into(), None)
    );
    let quarantined: i64 = journal(&node.home)
        .query_row(
            "SELECT count(*) FROM legacy_quarantine
             WHERE reason = 'missing_parent' AND item_id = ?1",
            rusqlite::params![ORPHAN],
            |row| row.get(0),
        )
        .expect("quarantine row");
    assert_eq!(quarantined, 1);

    // A later rollback bundle carries the accepted orphan, without inventing it
    // as a v1 message and without any content.
    let bundle = root.join("bundle");
    let (rolled, code) = cutover_export(&node, "orphan", &bundle);
    assert_eq!(code, Some(0), "{rolled}");
    assert_eq!(rolled["data"]["state"].as_str(), Some("rolled_back"));
    let quarantine: Value =
        serde_json::from_slice(&fs::read(bundle.join("quarantine.json")).expect("quarantine"))
            .expect("parse");
    let items = quarantine["items"].as_array().expect("items");
    assert!(
        items.iter().any(|item| {
            item["item_id"].as_str() == Some(ORPHAN)
                && item["item_kind"].as_str() == Some("message")
                && item["reason"].as_str() == Some("missing_parent")
        }),
        "{quarantine}"
    );
    assert!(
        !bundle.join("INFRA").join(ORPHAN).exists(),
        "an unresolved reply is never invented in the bundle"
    );
    let text = quarantine.to_string();
    assert!(!text.contains(BODY_MARKER), "{text}");
    assert!(!text.contains(SUBJECT_MARKER), "{text}");

    let _ = fs::remove_dir_all(&root);
}

/// Finding 4: the two documented safety refusals have focused evidence. A local
/// `history apply` never evicts a message whose body is still in a pending or
/// held publication, and a cutover-frozen attachment refuses `channel start`.
#[test]
fn a_pending_publication_refuses_a_local_trim_and_a_frozen_cutover_refuses_start() {
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let mut node = Node::new();
    create_channel(&node, "guard", "owner");
    attach(&node, &share, "guard");
    let channel = channel_id(&node, "guard");
    node.guard.take();
    seed_resolved_thread_with_pending(&node.home, "guard");
    node.restart();

    // A pending publication blocks a local trim.
    let (preview, code) = run_json(
        &node,
        &[
            "history",
            "preview",
            "--channel",
            "guard",
            "--scope",
            "local",
            "--before",
            "2030-01-01T00:00:00Z",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{preview}");
    assert_eq!(preview["data"]["counts"]["messages"].as_i64(), Some(3));
    let preview_id = preview["data"]["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (applied, code) = run_json(
        &node,
        &["history", "apply", "--preview", &preview_id, "--json"],
    );
    assert_eq!(code, Some(6), "{applied}");
    assert_eq!(applied["error"]["code"].as_str(), Some("legacy_conflict"));
    assert_eq!(
        applied["error"]["details"]["reason"].as_str(),
        Some("pending_publication")
    );
    // The preview would take three of these.
    let kept = || -> i64 {
        journal(&node.home)
            .query_row(
                "SELECT count(*) FROM messages
                 WHERE channel_id = ?1 AND evicted_at IS NULL AND body <> ''",
                [&channel],
                |row| row.get(0),
            )
            .expect("messages")
    };
    assert_eq!(kept(), 4);

    // Freeze holds the publication; the same guard still refuses the trim, and a
    // cutover-frozen attachment refuses channel start.
    let (planned, code) = cutover(&node, "plan", "guard");
    assert_eq!(code, Some(0), "{planned}");
    let (frozen, code) = cutover(&node, "freeze", "guard");
    assert_eq!(code, Some(0), "{frozen}");
    assert_eq!(publish_state(&node.home, &channel, TRIM_PENDING), "held");
    let (preview, code) = run_json(
        &node,
        &[
            "history",
            "preview",
            "--channel",
            "guard",
            "--scope",
            "local",
            "--before",
            "2030-01-01T00:00:00Z",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{preview}");
    let preview_id = preview["data"]["preview_id"]
        .as_str()
        .expect("preview id")
        .to_owned();
    let (applied, code) = run_json(
        &node,
        &["history", "apply", "--preview", &preview_id, "--json"],
    );
    assert_eq!(code, Some(6), "{applied}");
    assert_eq!(
        applied["error"]["details"]["reason"].as_str(),
        Some("pending_publication")
    );
    assert_eq!(kept(), 4);
    let (started, code) = run_json(&node, &["channel", "start", "guard"]);
    assert_eq!(code, Some(6), "{started}");
    assert_eq!(started["error"]["code"].as_str(), Some("legacy_conflict"));
    assert_eq!(
        started["error"]["details"]["reason"].as_str(),
        Some("cutover_frozen")
    );
    assert_eq!(channel_desired(&node.home, &channel), "stopped");

    let _ = fs::remove_dir_all(&root);
}

/// Finding 6: a non-UTF-8 role entry is reported by the inventory and the
/// import, and parity cannot claim equality while an entry was skipped.
/// The file system of macOS cannot hold such a name.
#[cfg(target_os = "linux")]
#[test]
fn a_non_utf8_share_entry_is_reported_and_blocks_parity() {
    use std::os::unix::ffi::OsStringExt;
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let invalid_name = std::ffi::OsString::from_vec(vec![b'n', 0x80, b'x']);
    fs::create_dir(share.join("INFRA").join(&invalid_name)).expect("invalid entry");

    let node = Node::new();
    let (inventory, code) = run_json(
        &node,
        &[
            "legacy",
            "inventory",
            "--share",
            share.to_str().expect("share path"),
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{inventory}");
    let problem = inventory["data"]["problems"]
        .as_array()
        .expect("problems")
        .iter()
        .find(|problem| problem["code"].as_str() == Some("invalid_name"))
        .expect("invalid_name problem");
    assert_eq!(problem["role"].as_str(), Some("INFRA"));
    assert_eq!(problem["count"].as_u64(), Some(1));
    assert!(problem["relative_path"].is_null());

    create_channel(&node, "names", "owner");
    attach(&node, &share, "names");
    let (imported, code) = run_json(
        &node,
        &[
            "legacy",
            "import",
            "--share",
            share.to_str().expect("share path"),
            "--channel",
            "names",
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(2));
    assert!(
        imported["data"]["problems"]
            .as_array()
            .expect("problems")
            .iter()
            .any(|problem| {
                problem["code"].as_str() == Some("invalid_name")
                    && problem["role"].as_str() == Some("INFRA")
            }),
        "{imported}"
    );
    let channel = channel_id(&node, "names");
    for action in ["plan", "freeze", "import-delta"] {
        let (value, code) = cutover(&node, action, "names");
        assert_eq!(code, Some(0), "{action}: {value}");
    }
    let (parity, code) = cutover(&node, "parity", "names");
    assert_eq!(code, Some(8), "{parity}");
    assert_eq!(
        parity["error"]["code"].as_str(),
        Some("legacy_parity_failed")
    );
    let fields = parity["error"]["details"]["fields"]
        .as_array()
        .expect("fields");
    assert!(
        fields.iter().any(|field| field == "counts"),
        "an unreadable entry is a count mismatch: {fields:?}"
    );
    assert_eq!(cutover_state(&node.home, &channel), "delta_imported");
    let (status, code) = cutover(&node, "status", "names");
    assert_eq!(code, Some(0), "{status}");
    assert_eq!(
        status["data"]["cutover"]["parity"]["report"]["share"]["invalid_names"].as_u64(),
        Some(1)
    );

    let _ = fs::remove_dir_all(&root);
}

/// Finding 6: the running adapter reports a non-UTF-8 peer entry as a
/// content-free `invalid_name` problem instead of silently skipping it.
/// The file system of macOS cannot hold such a name.
#[cfg(target_os = "linux")]
#[test]
fn the_adapter_reports_a_non_utf8_peer_entry() {
    use std::os::unix::ffi::OsStringExt;
    let root = scratch::dir(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share);
    let invalid_name = std::ffi::OsString::from_vec(vec![b'n', 0x80, b'x']);
    fs::create_dir(share.join("INFRA").join(&invalid_name)).expect("invalid entry");
    let node = Node::new();
    create_channel(&node, "names", "owner");
    attach(&node, &share, "names");
    let (started, code) = start_channel(&node, "names");
    assert_eq!(code, Some(0), "{started}");
    wait_for("the invalid name report", || {
        attachment_value(&node, "names")["last_error"].as_str() == Some("invalid_name")
    });
    let attachment = attachment_value(&node, "names");
    assert_eq!(attachment["last_error"].as_str(), Some("invalid_name"));
    let text = attachment.to_string();
    assert!(!text.contains("0x80"), "{text}");
    let (stopped, code) = run_json(&node, &["channel", "stop", "names"]);
    assert_eq!(code, Some(0), "{stopped}");

    let _ = fs::remove_dir_all(&root);
}
