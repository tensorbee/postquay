//! F-056 cutover and rollback rehearsal acceptance.
//!
//! Every share is synthetic and lives under a disposable temp directory
//! (S10-O1). The commands run through the real `postquay service` binary, so
//! the deferred scan, the journal compare-and-set and the export writer are the
//! production paths. Each test snapshots the share tree before and after every
//! Postquay command and proves nothing was created, locked, renamed or written
//! there (S10-R3). Native macOS and Windows acceptance is deferred to F-065.

#![cfg(target_os = "linux")]

mod support;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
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
    rusqlite::Connection::open(home.join("journal.sqlite")).expect("journal")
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

fn start_channel(node: &Node, channel: &str) {
    let output = agent::run(&node.home, &["channel", "start", channel]);
    assert!(
        output.status.success(),
        "channel start: {}",
        String::from_utf8_lossy(&output.stdout)
    );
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
    let root = std::env::temp_dir().join(format!("pq-f056-{}", Uuid::new_v4()));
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
    let root = std::env::temp_dir().join(format!("pq-f056-{}", Uuid::new_v4()));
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
    let root = std::env::temp_dir().join(format!("pq-f056-{}", Uuid::new_v4()));
    let share = root.join("share");
    base_share(&share);
    let node = Node::new();
    create_channel(&node, "activate", "owner");
    attach(&node, &share, "activate");
    import(&node, &share, "activate");
    let channel = channel_id(&node, "activate");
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
    // parity again, then activate.
    let (imported, code) = cutover(&node, "import-delta", "activate");
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(1));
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
    let root = std::env::temp_dir().join(format!("pq-f056-{}", Uuid::new_v4()));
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
    let root = std::env::temp_dir().join(format!("pq-f056-{}", Uuid::new_v4()));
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
