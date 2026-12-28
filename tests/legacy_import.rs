//! F-055 idempotent legacy history import acceptance.
//!
//! Every share here is synthetic and lives under a disposable temp directory
//! (S10-O1). No real Desktop/comms share, credential or channel is used. The
//! import runs through the real `postquay service` binary against a stopped
//! local channel, so the deferred chunk commit, the file-pool copies and the
//! journal writes are the production paths.

#![cfg(unix)]

mod support;
use support::agent::scratch;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::agent::{self, ServiceGuard};
use uuid::Uuid;

const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
const ROOT_A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const ANSWER_A1: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const RESOLUTION_A2: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const ROOT_B: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const ANSWER_B1: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
const STATUS_B2: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
const ROOT_C: &str = "11111111-2222-4333-8444-555555555555";
const CLARIFICATION_C1: &str = "22222222-3333-4444-8555-666666666666";
const ANSWER_C2: &str = "33333333-4444-4555-8666-777777777777";
const ACK_C3: &str = "44444444-5555-4666-8777-888888888888";
const BROKEN_REPLY: &str = "55555555-6666-4777-8888-999999999999";
const MISSING_ROOT: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
const UNKNOWN_PROCESSED: &str = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";
const BODY_MARKER: &str = "SYNTHETIC_LEGACY_BODY_5f055";
const SUBJECT_MARKER: &str = "SYNTHETIC_LEGACY_SUBJECT_5f055";
const EVIDENCE_BYTES: &[u8] = b"synthetic-evidence";
const DATA_BYTES: &[u8] = b"synthetic-data-bytes";

fn hex_sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn make_share(root: &Path, channel_id: &str) {
    fs::create_dir_all(root.join("OWNER")).expect("owner role");
    fs::create_dir_all(root.join("INFRA")).expect("infra role");
    fs::write(
        root.join("channel.json"),
        json!({
            "protocol_version": 1,
            "channel_id": channel_id,
            "roles": ["OWNER", "INFRA"],
            "poll_interval_ms": 250,
            "created_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string(),
    )
    .expect("channel");
    fs::write(root.join("PROTOCOL.md"), b"synthetic protocol description").expect("doc");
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

/// Write one complete peer message directory with the F-028 manifest rule and
/// return the legacy manifest digest.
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
    attachments: &[(&str, &[u8])],
) -> String {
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
    let mut files: Vec<(String, u64, String)> = vec![
        (
            "message.json".to_owned(),
            message.len() as u64,
            hex_sha(message.as_bytes()),
        ),
        ("body.txt".to_owned(), body.len() as u64, hex_sha(body)),
    ];
    for (name, bytes) in attachments {
        fs::write(dir.join(name), bytes).expect("attachment");
        files.push(((*name).to_owned(), bytes.len() as u64, hex_sha(bytes)));
    }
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
    digest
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

/// The standard synthetic share: three roots, seven replies, one resolution,
/// one status, two attachments, one broken chain and an incomplete OWNER
/// state file with one unknown processed ID.
fn standard_share(share: &Path) {
    make_share(share, CHANNEL);
    let body = |id: &str| format!("{BODY_MARKER}-{id}").into_bytes();
    write_peer_message(
        share,
        "OWNER",
        ROOT_A,
        ROOT_A,
        None,
        "question",
        "2026-01-02T03:00:00.000Z",
        SUBJECT_MARKER,
        &body(ROOT_A),
        &[],
    );
    write_peer_message(
        share,
        "INFRA",
        ANSWER_A1,
        ROOT_A,
        Some(ROOT_A),
        "answer",
        "2026-01-02T03:01:00.000Z",
        SUBJECT_MARKER,
        &body(ANSWER_A1),
        &[("evidence.bin", EVIDENCE_BYTES)],
    );
    write_peer_message(
        share,
        "OWNER",
        RESOLUTION_A2,
        ROOT_A,
        Some(ANSWER_A1),
        "resolution",
        "2026-01-02T03:02:00.000Z",
        SUBJECT_MARKER,
        &body(RESOLUTION_A2),
        &[],
    );
    write_peer_message(
        share,
        "INFRA",
        ROOT_B,
        ROOT_B,
        None,
        "question",
        "2026-01-02T03:03:00.000Z",
        SUBJECT_MARKER,
        &body(ROOT_B),
        &[],
    );
    write_peer_message(
        share,
        "OWNER",
        ANSWER_B1,
        ROOT_B,
        Some(ROOT_B),
        "answer",
        "2026-01-02T03:04:00.000Z",
        SUBJECT_MARKER,
        &body(ANSWER_B1),
        &[],
    );
    write_peer_message(
        share,
        "INFRA",
        STATUS_B2,
        ROOT_B,
        Some(ANSWER_B1),
        "status",
        "2026-01-02T03:05:00.000Z",
        "blocked",
        &body(STATUS_B2),
        &[],
    );
    write_peer_message(
        share,
        "OWNER",
        ROOT_C,
        ROOT_C,
        None,
        "question",
        "2026-01-02T03:06:00.000Z",
        SUBJECT_MARKER,
        &body(ROOT_C),
        &[("data.bin", DATA_BYTES)],
    );
    write_peer_message(
        share,
        "INFRA",
        CLARIFICATION_C1,
        ROOT_C,
        Some(ROOT_C),
        "clarification",
        "2026-01-02T03:07:00.000Z",
        SUBJECT_MARKER,
        &body(CLARIFICATION_C1),
        &[],
    );
    write_peer_message(
        share,
        "OWNER",
        ANSWER_C2,
        ROOT_C,
        Some(CLARIFICATION_C1),
        "answer",
        "2026-01-02T03:08:00.000Z",
        SUBJECT_MARKER,
        &body(ANSWER_C2),
        &[],
    );
    write_peer_message(
        share,
        "INFRA",
        ACK_C3,
        ROOT_C,
        Some(ANSWER_C2),
        "ack",
        "2026-01-02T03:09:00.000Z",
        SUBJECT_MARKER,
        &body(ACK_C3),
        &[],
    );
    // A reply whose parent and thread are both absent: skipped and reported.
    write_peer_message(
        share,
        "OWNER",
        BROKEN_REPLY,
        MISSING_ROOT,
        Some(MISSING_ROOT),
        "answer",
        "2026-01-02T03:10:00.000Z",
        SUBJECT_MARKER,
        &body(BROKEN_REPLY),
        &[],
    );
    write_state(share, "OWNER", &[ROOT_A, UNKNOWN_PROCESSED]);
    write_state(
        share,
        "INFRA",
        &[ANSWER_A1, ROOT_B, STATUS_B2, CLARIFICATION_C1, ACK_C3],
    );
}

struct Node {
    home: PathBuf,
    _guard: ServiceGuard,
}

fn node() -> Node {
    let home = agent::home();
    fs::create_dir_all(&home).expect("state dir");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let guard = agent::start(&home);
    agent::wait_ready(&home);
    Node {
        home,
        _guard: guard,
    }
}

fn run_json(home: &Path, args: &[&str]) -> (Value, Option<i32>) {
    let output = agent::run(home, args);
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

fn import(
    node: &Node,
    share: &Path,
    channel: &str,
    map: &str,
    dry_run: bool,
) -> (Value, Option<i32>) {
    let mut args = vec![
        "legacy",
        "import",
        "--share",
        share.to_str().expect("share path"),
        "--channel",
        channel,
        "--map",
        map,
        "--json",
    ];
    if dry_run {
        args.push("--dry-run");
    }
    run_json(&node.home, &args)
}

fn attach(node: &Node, share: &Path, channel: &str) {
    let (value, code) = run_json(
        &node.home,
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

fn journal(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(home.join("journal.sqlite")).expect("journal")
}

fn count(connection: &rusqlite::Connection, table: &str, channel_id: &str) -> i64 {
    connection
        .query_row(
            &format!("SELECT count(*) FROM {table} WHERE channel_id = ?1"),
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("count")
}

fn channel_id(node: &Node, channel: &str) -> String {
    let connection = journal(&node.home);
    connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("channel id")
}

fn spool_files(home: &Path) -> usize {
    fs::read_dir(home.join("spool"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_file())
                .count()
        })
        .unwrap_or(0)
}

/// Every entry, size, mode and modification time under the share root. Reading
/// a directory never changes its mtime, so a stable snapshot proves the import
/// did not create, lock, rename or write anything in the source share (S10-R3).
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

fn ensure_member(connection: &rusqlite::Connection, channel_id: &str, name: &str) -> String {
    if let Ok(agent_id) = connection.query_row(
        "SELECT agent_id FROM memberships WHERE channel_id = ?1 AND display_name = ?2",
        rusqlite::params![channel_id, name],
        |row| row.get::<_, String>(0),
    ) {
        return agent_id;
    }
    let agent_id = Uuid::new_v4().to_string();
    connection
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
            rusqlite::params![agent_id, name],
        )
        .expect("agent");
    connection
        .execute(
            "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
             VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z')",
            rusqlite::params![channel_id, agent_id, name],
        )
        .expect("membership");
    agent_id
}

fn message_ids(connection: &rusqlite::Connection, channel_id: &str) -> Vec<String> {
    let mut statement = connection
        .prepare(
            "SELECT message_id FROM messages WHERE channel_id = ?1 ORDER BY created_at, message_id",
        )
        .expect("prepare");
    statement
        .query_map(rusqlite::params![channel_id], |row| row.get::<_, String>(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect()
}

#[test]
fn double_import_is_idempotent_and_preserves_legacy_provenance() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    standard_share(&share);
    let node = node();
    create_channel(&node, "migration", "owner");
    let channel = channel_id(&node, "migration");

    let before = snapshot(&share);
    let (first, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{first}");
    let data = &first["data"];
    assert_eq!(data["channel"].as_str(), Some("migration"));
    assert_eq!(data["channel_id"].as_str(), Some(channel.as_str()));
    assert_eq!(data["legacy_channel_id"].as_str(), Some(CHANNEL));
    assert_eq!(data["dry_run"].as_bool(), Some(false));
    assert_eq!(data["inserted"].as_i64(), Some(10));
    assert_eq!(data["skipped"].as_i64(), Some(0));
    assert_eq!(data["honoured_retirements"].as_i64(), Some(0));
    assert_eq!(data["has_more"].as_bool(), Some(false));
    assert_eq!(data["complete"].as_bool(), Some(true));
    let batch_id = data["batch_id"].as_str().expect("batch id").to_owned();
    assert_eq!(batch_id.len(), 36);
    let ordered_digest = data["ordered_digest"].as_str().expect("digest").to_owned();
    assert_eq!(ordered_digest.len(), 64);
    assert_eq!(data["counts"]["messages"].as_i64(), Some(10));
    assert_eq!(data["counts"]["attachments"].as_i64(), Some(2));
    assert_eq!(data["counts"]["roots"].as_i64(), Some(3));
    assert_eq!(data["counts"]["replies"].as_i64(), Some(7));
    assert_eq!(data["counts"]["unresolved_threads"].as_i64(), Some(1));
    assert!(data["counts"]["bytes"].as_u64().expect("bytes") > 0);
    let unresolved = data["unresolved"].as_array().expect("unresolved");
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0]["message_id"].as_str(), Some(BROKEN_REPLY));
    assert_eq!(unresolved[0]["thread_id"].as_str(), Some(MISSING_ROOT));
    assert_eq!(unresolved[0]["parent_id"].as_str(), Some(MISSING_ROOT));
    assert_eq!(unresolved[0]["reason"].as_str(), Some("missing_parent"));
    let states = data["state"].as_array().expect("state");
    assert_eq!(states.len(), 2);
    assert_eq!(states[0]["role"].as_str(), Some("OWNER"));
    assert_eq!(states[0]["present"].as_bool(), Some(true));
    assert_eq!(states[0]["processed"].as_i64(), Some(2));
    assert_eq!(states[0]["unknown"].as_i64(), Some(1));
    assert_eq!(states[1]["role"].as_str(), Some("INFRA"));
    assert_eq!(states[1]["processed"].as_i64(), Some(5));
    assert_eq!(states[1]["unknown"].as_i64(), Some(0));
    let problems = data["problems"].as_array().expect("problems");
    assert!(
        problems
            .iter()
            .any(|problem| problem["code"] == "state_incomplete" && problem["role"] == "OWNER"),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem["code"] == "state_unknown" && problem["role"] == "OWNER"),
        "{problems:?}"
    );
    // The report carries IDs, counts, digests and role names only.
    let text = serde_json::to_string(&first).expect("json");
    assert!(!text.contains(BODY_MARKER), "{text}");
    assert!(!text.contains(SUBJECT_MARKER), "{text}");
    assert!(!text.contains("evidence.bin"), "{text}");
    assert!(!text.contains("data.bin"), "{text}");
    assert!(
        !text.contains(share.to_str().expect("share path")),
        "{text}"
    );

    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 10);
        assert_eq!(count(&connection, "events", &channel), 10);
        assert_eq!(count(&connection, "message_attachments", &channel), 2);
        assert_eq!(count(&connection, "legacy_import_messages", &channel), 10);
        assert_eq!(count(&connection, "legacy_import_batches", &channel), 1);
        assert_eq!(count(&connection, "wake_records", &channel), 0);
        assert_eq!(count(&connection, "outbox", &channel), 0);
        assert_eq!(count(&connection, "held_drafts", &channel), 0);
        assert_eq!(count(&connection, "claim_leases", &channel), 0);
        let desired: String = connection
            .query_row(
                "SELECT desired_state FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("desired");
        assert_eq!(desired, "stopped", "the import never starts the channel");

        let expected = [
            ROOT_A,
            ANSWER_A1,
            RESOLUTION_A2,
            ROOT_B,
            ANSWER_B1,
            STATUS_B2,
            ROOT_C,
            CLARIFICATION_C1,
            ANSWER_C2,
            ACK_C3,
        ];
        let ids = message_ids(&connection, &channel);
        assert_eq!(ids.len(), 10);
        for id in expected {
            assert!(ids.contains(&id.to_owned()), "{id} must keep its ID");
        }
        assert!(!ids.contains(&BROKEN_REPLY.to_owned()));

        // Every imported message keeps its legacy timestamp and provenance, and
        // is never attributed to this device, account or session.
        let mut statement = connection
            .prepare(
                "SELECT m.message_id, m.created_at, i.sender_role, m.actor_agent_name,
                        m.actor_account_id, m.actor_username, m.actor_device_id,
                        m.actor_hostname, m.actor_session_id, i.legacy_created_at,
                        i.manifest_digest, i.manifest_json
                 FROM messages m
                 JOIN legacy_import_messages i
                   ON i.channel_id = m.channel_id AND i.legacy_message_id = m.message_id
                 WHERE m.channel_id = ?1",
            )
            .expect("prepare provenance");
        let rows = statement
            .query_map(rusqlite::params![channel], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, String>(11)?,
                ))
            })
            .expect("query provenance")
            .map(|row| row.expect("row"))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 10);
        for (
            message_id,
            created_at,
            sender_role,
            actor_agent_name,
            account,
            username,
            device,
            hostname,
            session,
            legacy_created_at,
            manifest_digest,
            manifest_json,
        ) in rows
        {
            assert_eq!(created_at, legacy_created_at);
            assert!(
                created_at.starts_with("2026-01-02T03:"),
                "{message_id} keeps the legacy timestamp"
            );
            assert_eq!(actor_agent_name, sender_role);
            assert_eq!(account, "legacy");
            assert_eq!(username, "legacy");
            assert_eq!(device, "legacy");
            assert_eq!(hostname, "legacy");
            assert_eq!(session, "legacy");
            assert_eq!(manifest_digest.len(), 64);
            assert!(manifest_json.contains("manifest_digest"));
            let expected_role = if message_id == ANSWER_A1
                || message_id == ROOT_B
                || message_id == STATUS_B2
                || message_id == CLARIFICATION_C1
                || message_id == ACK_C3
            {
                "INFRA"
            } else {
                "OWNER"
            };
            assert_eq!(sender_role, expected_role, "{message_id}");
        }

        // Each attachment is verified local content with the legacy digest.
        let mut statement = connection
            .prepare(
                "SELECT message_id, attachment_index, name, size_bytes, sha256,
                        origin, verification_state
                 FROM message_attachments WHERE channel_id = ?1
                 ORDER BY message_id, attachment_index",
            )
            .expect("prepare attachments");
        let attachments = statement
            .query_map(rusqlite::params![channel], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            })
            .expect("query attachments")
            .map(|row| row.expect("row"))
            .collect::<Vec<_>>();
        assert_eq!(attachments.len(), 2);
        for (message_id, index, name, size, sha, origin, verification) in attachments {
            assert_eq!(origin, "local");
            assert_eq!(verification, "verified");
            assert!(index >= 1);
            let (expected_name, expected_bytes) = match message_id.as_str() {
                ANSWER_A1 => ("evidence.bin", EVIDENCE_BYTES),
                ROOT_C => ("data.bin", DATA_BYTES),
                other => panic!("unexpected attachment message {other}"),
            };
            assert_eq!(name, expected_name);
            assert_eq!(size as u64, expected_bytes.len() as u64);
            assert_eq!(sha, hex_sha(expected_bytes));
        }

        // One published event per message at consecutive local sequences.
        let mut statement = connection
            .prepare(
                "SELECT sequence, kind, json_extract(payload, '$.message_id')
                 FROM events WHERE channel_id = ?1 ORDER BY sequence",
            )
            .expect("prepare events");
        let events = statement
            .query_map(rusqlite::params![channel], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .expect("query events")
            .map(|row| row.expect("row"))
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 10);
        for (offset, (sequence, kind, message_id)) in events.iter().enumerate() {
            assert_eq!(*sequence, offset as i64 + 1);
            assert_eq!(kind, "message_published");
            assert!(ids.contains(message_id), "{message_id} has its event");
        }

        let batch: (String, i64, i64, i64, i64, i64, String, i64) = connection
            .query_row(
                "SELECT state, message_count, attachment_count, unresolved_count,
                        honoured_retirements, has_more, ordered_digest, bytes
                 FROM legacy_import_batches WHERE batch_id = ?1",
                rusqlite::params![batch_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .expect("batch");
        assert_eq!(batch.0, "partial");
        assert_eq!(batch.1, 10);
        assert_eq!(batch.2, 2);
        assert_eq!(batch.3, 1);
        assert_eq!(batch.4, 0);
        assert_eq!(batch.5, 0);
        assert_eq!(batch.6, ordered_digest);
        assert!(batch.7 > 0);
    }
    assert_eq!(
        spool_files(&node.home),
        2,
        "the private spool holds both files"
    );

    // A second run inserts nothing and writes no new batch row.
    let (second, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{second}");
    let data = &second["data"];
    assert_eq!(data["batch_id"], Value::Null);
    assert_eq!(data["inserted"].as_i64(), Some(0));
    assert_eq!(data["skipped"].as_i64(), Some(10));
    assert_eq!(data["honoured_retirements"].as_i64(), Some(0));
    assert_eq!(
        data["ordered_digest"].as_str(),
        Some(ordered_digest.as_str())
    );
    assert_eq!(data["has_more"].as_bool(), Some(false));
    assert_eq!(data["complete"].as_bool(), Some(true));
    assert_eq!(data["unresolved"].as_array().expect("unresolved").len(), 1);
    assert_eq!(data["counts"]["messages"].as_i64(), Some(10));
    assert_eq!(data["counts"]["attachments"].as_i64(), Some(2));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 10);
        assert_eq!(count(&connection, "events", &channel), 10);
        assert_eq!(count(&connection, "message_attachments", &channel), 2);
        assert_eq!(count(&connection, "legacy_import_batches", &channel), 1);
    }
    assert_eq!(spool_files(&node.home), 2);

    assert_eq!(
        snapshot(&share),
        before,
        "the import never writes the share"
    );

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

#[test]
fn a_dry_run_writes_nothing_and_reports_the_same_plan() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    standard_share(&share);
    let node = node();
    create_channel(&node, "migration", "owner");
    create_channel(&node, "dry", "owner");
    let channel = channel_id(&node, "dry");

    let before = snapshot(&share);
    let (report, code) = import(&node, &share, "dry", "OWNER=owner,INFRA=infra", true);
    assert_eq!(code, Some(0), "{report}");
    let data = &report["data"];
    assert_eq!(data["dry_run"].as_bool(), Some(true));
    assert_eq!(data["batch_id"], Value::Null);
    assert_eq!(data["inserted"].as_i64(), Some(0));
    assert_eq!(data["skipped"].as_i64(), Some(0));
    assert_eq!(data["counts"]["messages"].as_i64(), Some(10));
    assert_eq!(data["counts"]["attachments"].as_i64(), Some(2));
    assert_eq!(data["counts"]["roots"].as_i64(), Some(3));
    assert_eq!(data["counts"]["replies"].as_i64(), Some(7));
    assert_eq!(data["has_more"].as_bool(), Some(false));
    let dry_digest = data["ordered_digest"].as_str().expect("digest").to_owned();

    // The dry run performed the full preflight but wrote nothing: no batch, no
    // membership, no message, no event, no spool file.
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 0);
        assert_eq!(count(&connection, "events", &channel), 0);
        assert_eq!(count(&connection, "message_attachments", &channel), 0);
        assert_eq!(count(&connection, "legacy_import_batches", &channel), 0);
        assert_eq!(count(&connection, "legacy_import_messages", &channel), 0);
        let memberships: i64 = connection
            .query_row(
                "SELECT count(*) FROM memberships WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("memberships");
        assert_eq!(memberships, 1, "only the creator membership exists");
    }
    assert_eq!(spool_files(&node.home), 0);
    assert_eq!(snapshot(&share), before);

    // A real run of the same share reports the same ordered digest.
    let (real, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{real}");
    assert_eq!(real["data"]["inserted"].as_i64(), Some(10));
    assert_eq!(
        real["data"]["ordered_digest"].as_str(),
        Some(dry_digest.as_str())
    );
    assert_eq!(snapshot(&share), before);

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

#[test]
fn a_tampered_share_is_refused_before_any_write() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    standard_share(&share);
    // Change a body without updating the manifest.
    fs::write(
        share.join("INFRA").join(ANSWER_A1).join("body.txt"),
        b"tampered-body",
    )
    .expect("tamper");
    let node = node();
    create_channel(&node, "migration", "owner");
    let channel = channel_id(&node, "migration");

    let before = snapshot(&share);
    let (report, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(8), "{report}");
    assert_eq!(
        report["error"]["code"].as_str(),
        Some("legacy_manifest_mismatch")
    );
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 0);
        assert_eq!(count(&connection, "events", &channel), 0);
        assert_eq!(count(&connection, "legacy_import_batches", &channel), 0);
        assert_eq!(count(&connection, "legacy_import_messages", &channel), 0);
    }
    assert_eq!(snapshot(&share), before);

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

#[test]
fn a_retirement_record_is_honoured_and_a_changed_message_is_a_conflict() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    standard_share(&share);
    let node = node();
    create_channel(&node, "migration", "owner");
    // An attached, stopped channel is the F-056 cutover target; it creates the
    // two mapped memberships and never starts a writer while stopped.
    attach(&node, &share, "migration");
    let channel = channel_id(&node, "migration");

    // A purely local channel cannot be locally trimmed (F-045's conservative
    // `local_only_history` barrier), so the retirement record is seeded exactly
    // as a local trim leaves it: an evicted placeholder with empty content and
    // no attachment rows.
    {
        let connection = journal(&node.home);
        let owner = ensure_member(&connection, &channel, "owner");
        let infra = ensure_member(&connection, &channel, "infra");
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body,
                  manifest_digest, created_at, evicted_at, eviction_reason)
                 VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, '', '', NULL,
                         '2026-01-02T03:00:00.000Z', '2026-03-01T00:00:00Z', 'local_trim')",
                rusqlite::params![channel, ROOT_A, owner, infra],
            )
            .expect("retired root");
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body,
                  manifest_digest, created_at, evicted_at, eviction_reason)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, 'answer', 0, '', '', NULL,
                         '2026-01-02T03:01:00.000Z', '2026-03-01T00:00:00Z', 'local_trim')",
                rusqlite::params![channel, ANSWER_A1, ROOT_A, infra, owner],
            )
            .expect("retired reply");
    }

    let (report, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{report}");
    let data = &report["data"];
    assert_eq!(data["inserted"].as_i64(), Some(8));
    assert_eq!(data["skipped"].as_i64(), Some(0));
    assert_eq!(data["honoured_retirements"].as_i64(), Some(2));
    assert_eq!(data["counts"]["messages"].as_i64(), Some(10));
    assert_eq!(data["complete"].as_bool(), Some(true));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 10);
        assert_eq!(count(&connection, "legacy_import_messages", &channel), 8);
        // The retired placeholders stay empty and get no attachment rows.
        for (message_id, body, subject) in [(ROOT_A, "", ""), (ANSWER_A1, "", "")] {
            let row: (String, String, Option<String>) = connection
                .query_row(
                    "SELECT body, subject, evicted_at FROM messages
                     WHERE channel_id = ?1 AND message_id = ?2",
                    rusqlite::params![channel, message_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("placeholder");
            assert_eq!(row.0, body, "{message_id} stays empty");
            assert_eq!(row.1, subject, "{message_id} stays empty");
            assert!(row.2.is_some(), "{message_id} keeps its eviction marker");
        }
        let attachments: i64 = connection
            .query_row(
                "SELECT count(*) FROM message_attachments
                 WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![channel, ANSWER_A1],
                |row| row.get(0),
            )
            .expect("attachment count");
        assert_eq!(attachments, 0, "a retired attachment is never re-created");
    }

    // Change an imported message's body under the same ID: a conflict, never an
    // overwrite, and nothing is written.
    let original_body = format!("{BODY_MARKER}-{ANSWER_C2}").into_bytes();
    write_peer_message(
        &share,
        "OWNER",
        ANSWER_C2,
        ROOT_C,
        Some(CLARIFICATION_C1),
        "answer",
        "2026-01-02T03:08:00.000Z",
        SUBJECT_MARKER,
        b"changed-body",
        &[],
    );
    let (conflict, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(6), "{conflict}");
    assert_eq!(conflict["error"]["code"].as_str(), Some("legacy_conflict"));
    assert_eq!(
        conflict["error"]["details"]["reason"].as_str(),
        Some("content_changed")
    );
    {
        let connection = journal(&node.home);
        let body: String = connection
            .query_row(
                "SELECT body FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![channel, ANSWER_C2],
                |row| row.get(0),
            )
            .expect("body");
        assert_eq!(body.as_bytes(), original_body.as_slice());
        assert_eq!(count(&connection, "legacy_import_batches", &channel), 1);
        assert_eq!(count(&connection, "messages", &channel), 10);
    }

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

#[test]
fn isolation_role_map_and_frozen_publish_rules() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    standard_share(&share);
    let node = node();

    // A profile-backed channel is a remote transport and is never a target.
    create_channel(&node, "remote-channel", "owner");
    {
        let connection = journal(&node.home);
        let profile_id = "00000000-0000-4000-8000-0000000000f1";
        connection
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, organisation_id, organisation_name,
                  subject, account_id, device_id, credential_ref, desired_state,
                  observed_state, last_error, created_at, updated_at)
                 VALUES (?1, 'ops', 'https://comms.example.test',
                         '00000000-0000-4000-8000-000000000001', 'Synthetic',
                         'subject', '00000000-0000-4000-8000-0000000000a1',
                         '00000000-0000-4000-8000-0000000000d1', NULL,
                         'signed_out', 'signed_out', NULL,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![profile_id],
            )
            .expect("profile");
        let channel = channel_id(&node, "remote-channel");
        connection
            .execute(
                "UPDATE channels SET profile_id = ?1, remote_channel_id = ?2
                 WHERE channel_id = ?3",
                rusqlite::params![profile_id, "00000000-0000-4000-8000-0000000000c1", channel],
            )
            .expect("remote channel");
    }
    let (remote, code) = import(
        &node,
        &share,
        "remote-channel",
        "OWNER=owner,INFRA=infra",
        false,
    );
    assert_eq!(code, Some(2), "{remote}");
    assert_eq!(
        remote["error"]["code"].as_str(),
        Some("legacy_not_isolated")
    );
    assert_eq!(
        remote["error"]["details"]["reason"].as_str(),
        Some("remote")
    );

    // A running channel is refused.
    create_channel(&node, "running-channel", "owner");
    {
        let connection = journal(&node.home);
        let channel = channel_id(&node, "running-channel");
        connection
            .execute(
                "UPDATE channels SET desired_state = 'running' WHERE channel_id = ?1",
                rusqlite::params![channel],
            )
            .expect("running");
    }
    let (running, code) = import(
        &node,
        &share,
        "running-channel",
        "OWNER=owner,INFRA=infra",
        false,
    );
    assert_eq!(code, Some(2), "{running}");
    assert_eq!(
        running["error"]["code"].as_str(),
        Some("legacy_not_isolated")
    );
    assert_eq!(
        running["error"]["details"]["reason"].as_str(),
        Some("running")
    );

    // A held draft is pending work.
    create_channel(&node, "held-channel", "owner");
    {
        let connection = journal(&node.home);
        let channel = channel_id(&node, "held-channel");
        let owner = ensure_member(&connection, &channel, "owner");
        connection
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, '{\"parent_id\":null}',
                         'stale_generation', '2026-01-01T00:00:00Z')",
                rusqlite::params![
                    channel,
                    owner,
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    "a".repeat(64)
                ],
            )
            .expect("held draft");
    }
    let (held, code) = import(
        &node,
        &share,
        "held-channel",
        "OWNER=owner,INFRA=infra",
        false,
    );
    assert_eq!(code, Some(2), "{held}");
    assert_eq!(
        held["error"]["details"]["reason"].as_str(),
        Some("pending_work")
    );
    assert_eq!(held["error"]["details"]["counts"]["held"].as_i64(), Some(1));

    // A pending legacy publication is pending work; a held one is allowed
    // because a frozen adapter cannot publish it.
    create_channel(&node, "pending-channel", "owner");
    create_channel(&node, "frozen-channel", "owner");
    // The frozen channel is the F-056 cutover target: attached, stopped and
    // frozen, with a held publication the frozen adapter cannot publish.
    attach(&node, &share, "frozen-channel");
    {
        let connection = journal(&node.home);
        let frozen = channel_id(&node, "frozen-channel");
        connection
            .execute(
                "UPDATE legacy_attachments
                 SET state = 'frozen', freeze_reason = 'cutover'
                 WHERE channel_id = ?1",
                rusqlite::params![frozen],
            )
            .expect("freeze");
        for (name, state) in [("pending-channel", "pending"), ("frozen-channel", "held")] {
            let channel = channel_id(&node, name);
            let owner = ensure_member(&connection, &channel, "owner");
            let infra = ensure_member(&connection, &channel, "infra");
            let message_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      recipient_agent_id, kind, requires_response, subject, body,
                      created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, '', '',
                             '2026-01-01T00:00:00Z')",
                    rusqlite::params![channel, message_id, owner, infra],
                )
                .expect("local message");
            connection
                .execute(
                    "INSERT INTO legacy_publish
                     (channel_id, message_id, state, attempts, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 0, '2026-01-01T00:00:00Z',
                             '2026-01-01T00:00:00Z')",
                    rusqlite::params![channel, message_id, state],
                )
                .expect("publish row");
        }
    }
    let (pending, code) = import(
        &node,
        &share,
        "pending-channel",
        "OWNER=owner,INFRA=infra",
        false,
    );
    assert_eq!(code, Some(2), "{pending}");
    assert_eq!(
        pending["error"]["details"]["counts"]["pending_publish"].as_i64(),
        Some(1)
    );
    assert_eq!(
        pending["error"]["details"]["reason"].as_str(),
        Some("pending_work")
    );

    // The frozen channel imports: a held publish does not block the delta.
    let frozen_channel = channel_id(&node, "frozen-channel");
    let (frozen, code) = import(
        &node,
        &share,
        "frozen-channel",
        "OWNER=owner,INFRA=infra",
        false,
    );
    assert_eq!(code, Some(0), "{frozen}");
    assert_eq!(frozen["data"]["inserted"].as_i64(), Some(10));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &frozen_channel), 11);
        assert_eq!(
            count(&connection, "legacy_import_messages", &frozen_channel),
            10
        );
    }

    // The role map must name exactly OWNER and INFRA with two distinct agents.
    create_channel(&node, "map-channel", "owner");
    for map in [
        "OWNER=owner",
        "OWNER=owner,INFRA=owner",
        "OWNER=owner,INFRA=infra,BOGUS=other",
        "OWNER=owner,INFRA=infra,OWNER=other",
    ] {
        let (refused, code) = import(&node, &share, "map-channel", map, false);
        assert_eq!(code, Some(2), "{map}: {refused}");
        assert_eq!(
            refused["error"]["code"].as_str(),
            Some("legacy_role_map_conflict"),
            "{map}"
        );
    }
    {
        let connection = journal(&node.home);
        let channel = channel_id(&node, "map-channel");
        assert_eq!(count(&connection, "messages", &channel), 0);
        assert_eq!(count(&connection, "legacy_import_batches", &channel), 0);
    }

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

#[test]
fn a_broken_chain_is_reported_and_imported_when_the_parent_arrives() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    write_peer_message(
        &share,
        "OWNER",
        BROKEN_REPLY,
        MISSING_ROOT,
        Some(MISSING_ROOT),
        "answer",
        "2026-01-02T03:10:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{BROKEN_REPLY}").as_bytes(),
        &[],
    );
    write_state(&share, "OWNER", &[BROKEN_REPLY]);
    write_state(&share, "INFRA", &[]);
    let node = node();
    create_channel(&node, "migration", "owner");
    let channel = channel_id(&node, "migration");

    let (first, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{first}");
    let data = &first["data"];
    assert_eq!(data["inserted"].as_i64(), Some(0));
    assert_eq!(data["batch_id"], Value::Null, "nothing new writes no batch");
    assert_eq!(data["counts"]["messages"].as_i64(), Some(0));
    assert_eq!(data["counts"]["unresolved_threads"].as_i64(), Some(1));
    let unresolved = data["unresolved"].as_array().expect("unresolved");
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0]["message_id"].as_str(), Some(BROKEN_REPLY));
    assert_eq!(unresolved[0]["reason"].as_str(), Some("missing_parent"));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 0);
        assert_eq!(count(&connection, "legacy_import_batches", &channel), 0);
    }

    // The parent arrives: the reply is imported only now, after its parent.
    write_peer_message(
        &share,
        "OWNER",
        MISSING_ROOT,
        MISSING_ROOT,
        None,
        "question",
        "2026-01-02T03:00:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{MISSING_ROOT}").as_bytes(),
        &[],
    );
    let (second, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{second}");
    let data = &second["data"];
    assert_eq!(data["inserted"].as_i64(), Some(2));
    assert_eq!(data["skipped"].as_i64(), Some(0));
    assert_eq!(data["unresolved"].as_array().expect("unresolved").len(), 0);
    assert_eq!(data["has_more"].as_bool(), Some(false));
    assert_eq!(data["complete"].as_bool(), Some(true));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 2);
        assert_eq!(count(&connection, "events", &channel), 2);
        let parent: (Option<String>, String) = connection
            .query_row(
                "SELECT parent_id, thread_id FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![channel, BROKEN_REPLY],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("reply");
        assert_eq!(parent.0.as_deref(), Some(MISSING_ROOT));
        assert_eq!(parent.1, MISSING_ROOT);
        let order: Vec<(i64, String)> = {
            let mut statement = connection
                .prepare(
                    "SELECT sequence, json_extract(payload, '$.message_id')
                     FROM events WHERE channel_id = ?1 ORDER BY sequence",
                )
                .expect("prepare");
            statement
                .query_map(rusqlite::params![channel], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .expect("query")
                .map(|row| row.expect("row"))
                .collect()
        };
        assert_eq!(order[0], (1, MISSING_ROOT.to_owned()));
        assert_eq!(order[1], (2, BROKEN_REPLY.to_owned()));
    }

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

/// The file workers take fewer jobs at a time than one step can have files.
#[test]
fn an_import_with_many_small_files_finishes() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let names: Vec<String> = (0..8).map(|index| format!("note-{index}.txt")).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), b"synthetic".as_slice()))
        .collect();
    for index in 0..12 {
        let id = Uuid::new_v4().to_string();
        write_peer_message(
            &share,
            "OWNER",
            &id,
            &id,
            None,
            "question",
            &format!("2026-01-02T03:00:{index:02}.000Z"),
            SUBJECT_MARKER,
            b"synthetic",
            &files,
        );
    }
    write_state(&share, "OWNER", &[]);
    write_state(&share, "INFRA", &[]);
    let node = node();
    create_channel(&node, "migration", "owner");
    let (done, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{done}");
    assert_eq!(done["data"]["inserted"].as_i64(), Some(12));
    assert_eq!(spool_files(&node.home), 96);
    drop(node);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_bounded_import_commits_parent_first_and_resumes_on_the_next_run() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let timestamp =
        |offset: u64| format!("2026-01-02T03:{:02}:{:02}.000Z", offset / 60, offset % 60);
    write_peer_message(
        &share,
        "OWNER",
        MISSING_ROOT,
        MISSING_ROOT,
        None,
        "question",
        &timestamp(0),
        SUBJECT_MARKER,
        b"synthetic-root-body",
        &[],
    );
    // 504 replies: the run bound is 500 messages, so the first run imports the
    // root and 499 replies and reports `has_more`.
    let mut replies = Vec::new();
    for offset in 1..=504u64 {
        let id = Uuid::new_v4().to_string();
        let role = if offset % 2 == 0 { "INFRA" } else { "OWNER" };
        let kind = if offset % 2 == 0 { "answer" } else { "ack" };
        write_peer_message(
            &share,
            role,
            &id,
            MISSING_ROOT,
            Some(MISSING_ROOT),
            kind,
            &timestamp(offset),
            SUBJECT_MARKER,
            format!("synthetic-reply-{offset}").as_bytes(),
            &[],
        );
        replies.push(id);
    }
    write_state(&share, "OWNER", &[]);
    write_state(&share, "INFRA", &[]);
    let node = node();
    create_channel(&node, "migration", "owner");
    let channel = channel_id(&node, "migration");

    let (first, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{first}");
    assert_eq!(first["data"]["inserted"].as_i64(), Some(500));
    assert_eq!(first["data"]["has_more"].as_bool(), Some(true));
    assert_eq!(first["data"]["complete"].as_bool(), Some(false));
    assert_eq!(first["data"]["counts"]["messages"].as_i64(), Some(500));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 500);
        let state: String = connection
            .query_row(
                "SELECT state FROM legacy_import_batches WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("batch state");
        assert_eq!(state, "partial");
    }

    // The next run imports only the remaining replies and finishes the bound.
    let (second, code) = import(&node, &share, "migration", "OWNER=owner,INFRA=infra", false);
    assert_eq!(code, Some(0), "{second}");
    assert_eq!(second["data"]["inserted"].as_i64(), Some(5));
    assert_eq!(second["data"]["skipped"].as_i64(), Some(500));
    assert_eq!(second["data"]["has_more"].as_bool(), Some(false));
    assert_eq!(second["data"]["complete"].as_bool(), Some(true));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 505);
        assert_eq!(count(&connection, "events", &channel), 505);
        // Every reply is committed after its root, and every reply points at it.
        let root_sequence: i64 = connection
            .query_row(
                "SELECT sequence FROM events
                 WHERE channel_id = ?1
                   AND json_extract(payload, '$.message_id') = ?2",
                rusqlite::params![channel, MISSING_ROOT],
                |row| row.get(0),
            )
            .expect("root event");
        assert_eq!(root_sequence, 1, "the root is imported first");
        let bad: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages
                 WHERE channel_id = ?1 AND message_id <> ?2
                   AND (parent_id <> ?2 OR thread_id <> ?2)",
                rusqlite::params![channel, MISSING_ROOT],
                |row| row.get(0),
            )
            .expect("parents");
        assert_eq!(bad, 0);
        let sequences: Vec<i64> = {
            let mut statement = connection
                .prepare("SELECT sequence FROM events WHERE channel_id = ?1 ORDER BY sequence")
                .expect("prepare");
            statement
                .query_map(rusqlite::params![channel], |row| row.get::<_, i64>(0))
                .expect("query")
                .map(|row| row.expect("row"))
                .collect()
        };
        assert_eq!(sequences.len(), 505);
        for (offset, sequence) in sequences.iter().enumerate() {
            assert_eq!(*sequence, offset as i64 + 1);
        }
    }
    let imported: i64 = {
        let connection = journal(&node.home);
        count(&connection, "legacy_import_messages", &channel)
    };
    assert_eq!(imported, 505);

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

/// The SHA-256 of `len` zero bytes without materialising the whole buffer.
fn sha256_zeros(len: u64) -> String {
    let mut hasher = Sha256::new();
    let chunk = vec![0u8; 1024 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let take = remaining.min(chunk.len() as u64) as usize;
        hasher.update(&chunk[..take]);
        remaining -= take as u64;
    }
    format!("{:x}", hasher.finalize())
}

/// A one-root share whose single attachment is a sparse file of `len` zero
/// bytes. The import hashes the whole attachment in preflight, so a large one
/// keeps the worker busy while other requests are answered.
/// Large enough that several commands are answered before it was read.
const LARGE_BYTES: u64 = 100 * 1024 * 1024;

/// Detaching does nothing to a channel without a share, and its refusal says
/// when the service has begun the import.
fn wait_for_import(node: &Node) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let detach = agent::run(
            &node.home,
            &["legacy", "detach", "--channel", "migration", "--json"],
        );
        let answer = agent::envelope(&detach);
        if answer["error"]["details"]["reason"] == "import_running" {
            return;
        }
        assert!(Instant::now() < deadline, "no import began: {answer}");
    }
}

fn write_large_share(share: &Path, attachment: &str, len: u64) -> String {
    make_share(share, CHANNEL);
    let dir = share.join("OWNER").join(ROOT_A);
    fs::create_dir_all(&dir).expect("message dir");
    let body = format!("{BODY_MARKER}-{ROOT_A}").into_bytes();
    fs::write(dir.join("body.txt"), &body).expect("body");
    let message = json!({
        "message_id": ROOT_A,
        "thread_id": ROOT_A,
        "parent_id": null,
        "sender_role": "OWNER",
        "recipient_role": "INFRA",
        "kind": "question",
        "subject": SUBJECT_MARKER,
        "requires_response": true,
        "created_at": "2026-01-02T03:00:00.000Z",
        "body_file": "body.txt",
    })
    .to_string();
    fs::write(dir.join("message.json"), &message).expect("message");
    let path = dir.join(attachment);
    let file = fs::File::create(&path).expect("large attachment");
    file.set_len(len).expect("sparse size");
    drop(file);
    let files = vec![
        (
            "message.json".to_owned(),
            message.len() as u64,
            hex_sha(message.as_bytes()),
        ),
        ("body.txt".to_owned(), body.len() as u64, hex_sha(&body)),
        (attachment.to_owned(), len, sha256_zeros(len)),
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
    write_state(share, "OWNER", &[ROOT_A]);
    write_state(share, "INFRA", &[]);
    digest
}

#[test]
fn a_dry_run_refuses_a_corrupted_attachment_digest_and_writes_nothing() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    standard_share(&share);
    // Same size, different bytes: only the SHA-256 can detect the corruption.
    fs::write(
        share.join("INFRA").join(ANSWER_A1).join("evidence.bin"),
        b"synthetic-EVIDENCE",
    )
    .expect("corrupt attachment");
    let node = node();
    create_channel(&node, "dry", "owner");
    let channel = channel_id(&node, "dry");

    let before = snapshot(&share);
    let (report, code) = import(&node, &share, "dry", "OWNER=owner,INFRA=infra", true);
    assert_eq!(code, Some(8), "{report}");
    assert_eq!(
        report["error"]["code"].as_str(),
        Some("legacy_manifest_mismatch")
    );
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 0);
        assert_eq!(count(&connection, "events", &channel), 0);
        assert_eq!(count(&connection, "message_attachments", &channel), 0);
        assert_eq!(count(&connection, "legacy_import_batches", &channel), 0);
        assert_eq!(count(&connection, "legacy_import_messages", &channel), 0);
    }
    assert_eq!(spool_files(&node.home), 0);
    assert_eq!(
        snapshot(&share),
        before,
        "the dry run never writes the share"
    );

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

#[test]
fn a_slow_preflight_keeps_the_daemon_answering() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    write_large_share(&share, "large.bin", LARGE_BYTES);
    let node = node();
    create_channel(&node, "migration", "owner");
    let channel = channel_id(&node, "migration");
    let before = snapshot(&share);

    let home = node.home.clone();
    let share_path = share.clone();
    let handle = std::thread::spawn(move || {
        agent::run(
            &home,
            &[
                "legacy",
                "import",
                "--share",
                share_path.to_str().expect("share path"),
                "--channel",
                "migration",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--json",
            ],
        )
    });
    // The worker hashes the large attachment in preflight; the accept loop must
    // still answer another request before the import finishes (S5-R3).
    wait_for_import(&node);
    let started = Instant::now();
    let list = agent::run(&node.home, &["channel", "list", "--all", "--json"]);
    let elapsed = started.elapsed();
    assert!(
        list.status.success(),
        "channel list failed: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "channel list took {elapsed:?} during the preflight"
    );
    assert!(
        !handle.is_finished(),
        "the import finished before the concurrent read; the share was too small"
    );
    let output = handle.join().expect("import thread");
    let value = agent::envelope(&output);
    assert_eq!(output.status.code(), Some(0), "{value}");
    assert_eq!(value["data"]["inserted"].as_i64(), Some(1));
    assert_eq!(value["data"]["counts"]["attachments"].as_i64(), Some(1));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 1);
        assert_eq!(count(&connection, "message_attachments", &channel), 1);
    }
    assert_eq!(
        snapshot(&share),
        before,
        "the import never writes the share"
    );

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}

#[test]
fn channel_mutations_are_refused_while_an_import_is_running() {
    let root = scratch::dir(format!("pq-f055-{}", Uuid::new_v4()));
    let share = root.join("share");
    write_large_share(&share, "large.bin", LARGE_BYTES);
    let node = node();
    create_channel(&node, "migration", "owner");
    let channel = channel_id(&node, "migration");

    let home = node.home.clone();
    let share_path = share.clone();
    let handle = std::thread::spawn(move || {
        agent::run(
            &home,
            &[
                "legacy",
                "import",
                "--share",
                share_path.to_str().expect("share path"),
                "--channel",
                "migration",
                "--map",
                "OWNER=owner,INFRA=infra",
                "--json",
            ],
        )
    });
    wait_for_import(&node);

    // Starting the channel would let the deferred chunks commit into a running
    // channel.
    let start = agent::run(&node.home, &["channel", "start", "migration", "--json"]);
    assert_eq!(
        start.status.code(),
        Some(6),
        "channel start: {}",
        String::from_utf8_lossy(&start.stdout)
    );
    let value = agent::envelope(&start);
    assert_eq!(value["error"]["code"].as_str(), Some("legacy_conflict"));
    assert_eq!(
        value["error"]["details"]["reason"].as_str(),
        Some("import_running")
    );

    // Attaching an adapter now would race the deferred chunks.
    let attach = agent::run(
        &node.home,
        &[
            "legacy",
            "attach",
            "--share",
            share.to_str().expect("share path"),
            "--role",
            "OWNER",
            "--channel",
            "migration",
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert_eq!(
        attach.status.code(),
        Some(6),
        "legacy attach: {}",
        String::from_utf8_lossy(&attach.stdout)
    );
    let value = agent::envelope(&attach);
    assert_eq!(value["error"]["code"].as_str(), Some("legacy_conflict"));
    assert_eq!(
        value["error"]["details"]["reason"].as_str(),
        Some("import_running")
    );

    // Detaching is refused too, so the provenance cannot change mid-run.
    let detach = agent::run(
        &node.home,
        &["legacy", "detach", "--channel", "migration", "--json"],
    );
    assert_eq!(
        detach.status.code(),
        Some(6),
        "legacy detach: {}",
        String::from_utf8_lossy(&detach.stdout)
    );

    let output = handle.join().expect("import thread");
    let value = agent::envelope(&output);
    assert_eq!(output.status.code(), Some(0), "{value}");
    assert_eq!(value["data"]["inserted"].as_i64(), Some(1));
    {
        let connection = journal(&node.home);
        assert_eq!(count(&connection, "messages", &channel), 1);
        let desired: String = connection
            .query_row(
                "SELECT desired_state FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("desired state");
        assert_eq!(desired, "stopped", "the import never starts the channel");
    }

    let _ = fs::remove_dir_all(&root);
    agent::cleanup(&node.home);
}
